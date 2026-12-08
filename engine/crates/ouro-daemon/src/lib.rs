//! The Ouroboros v2 daemon core: opens one `.ouro` bundle, wires mind, arc and a model, and runs
//! journaled turns. Everything the CLI shows (`status`, `doctor`, `bundle inspect`,
//! `migrate-arc`, `run-turn`) is a method here, so the CLI stays a thin renderer.

pub mod synthetic;
pub mod tools;

use ouro_arc::{
    ArcError, ArcStore, ImportReceipt, InboundEvent, TYPED_KINDS, TurnStart, bundle_db_path,
    import_v1_arc,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::{ApprovalAnswer, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{MemorySink, TelemetryEvent};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnError, TurnOutcome, resume_turn, run_turn};
use ouro_core::{
    CancelToken, Clock, Message, ModelExecutor, OsRng, SystemBlock, SystemClock, ToolContext,
    ToolExecutor, Trust, estimate_tokens,
};
use ouro_mind::{
    Bundle, BundleError, CompactionConfig, CompactionContext, CompactionError, Compactor,
    ContextBudget, Diagnostic, FileTranscriptSink, LaneName, Severity,
};
use ouro_providers::{
    AnthropicConfig, CopilotConfig, OpenAiCompatConfig, ProviderSettings, ResponsesConfig,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use synthetic::{SYNTHETIC_PROVIDER, SyntheticModel};
pub use tools::DaemonTools;

pub const ENGINE_NAME: &str = "ouroboros-v2";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_TURN_ATTEMPTS: u32 = 3;
const DEFAULT_CONTEXT_WINDOW: usize = 128_000;
const STATIC_INSTRUCTIONS: &str = "You are the agent described by the psyche above. Act through your tools; keep durable memory in the desk record.";

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error(transparent)]
    Arc(#[from] ArcError),
    #[error("bundle has {} blocking problem(s); run `ouro-v2 doctor`", .0.len())]
    BundleNotReady(Vec<Diagnostic>),
    #[error("lane `{0}` has no provider and model; run `ouro use` for that lane")]
    LaneIncomplete(String),
    #[error("provider `{0}` is not supported by the v2 engine")]
    UnsupportedProvider(String),
    #[error("turn failed: {0}")]
    Turn(#[from] TurnError),
    #[error(transparent)]
    Compaction(#[from] CompactionError),
    #[error("session history at `{}` is unreadable: {detail}", path.display())]
    History { path: PathBuf, detail: String },
    #[error("hooks.json is invalid: {0}")]
    Hooks(String),
    #[error("no stored history for session `{0}`, so there is nothing to approve")]
    NoPendingApproval(String),
}

impl DaemonError {
    /// Stable machine code the CLI maps to a refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Bundle(_) => "bundle_unreadable",
            Self::Arc(_) => "arc_store_error",
            Self::BundleNotReady(_) => "bundle_not_ready",
            Self::LaneIncomplete(_) => "lane_incomplete",
            Self::UnsupportedProvider(_) => "provider_unsupported",
            Self::Turn(_) => "turn_failed",
            Self::Compaction(_) => "compaction_failed",
            Self::History { .. } => "history_unreadable",
            Self::Hooks(_) => "hooks_invalid",
            Self::NoPendingApproval(_) => "approval_not_found",
        }
    }
}

pub type Result<T> = std::result::Result<T, DaemonError>;

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub session: String,
    pub message: String,
    pub lane: LaneName,
    pub trust: Trust,
    /// Transport idempotency key. A replay of the same key never runs the model twice.
    pub inbound_key: Option<String>,
}

impl TurnRequest {
    pub fn new(session: &str, message: &str) -> Self {
        Self {
            session: session.into(),
            message: message.into(),
            lane: LaneName::Outward,
            trust: Trust::Friend,
            inbound_key: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnReport {
    /// `completed`, `completed_truncated`, `awaiting_approval`, `loop_broken`, `cancelled`,
    /// `budget_exceeded`, `timed_out`, `duplicate`, `in_progress` or `abandoned`.
    pub status: String,
    pub text: String,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub compacted: bool,
    pub approval: Option<Value>,
    pub inbound_key: String,
    pub events: Vec<String>,
}

impl TurnReport {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "text": self.text,
            "steps": self.steps,
            "usage": {"input_tokens": self.input_tokens, "output_tokens": self.output_tokens},
            "compacted": self.compacted,
            "approval": self.approval,
            "inbound_key": self.inbound_key,
            "events": self.events,
        })
    }
}

pub struct Daemon {
    bundle: Bundle,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    sink: Arc<MemorySink>,
    tools: Box<dyn ToolExecutor>,
    policy: PolicyEngine,
}

fn sanitize(session: &str) -> String {
    let clean: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() {
        "session".into()
    } else {
        clean
    }
}

fn counts(diagnostics: &[Diagnostic]) -> Value {
    let n = |sev| diagnostics.iter().filter(|d| d.severity == sev).count();
    json!({"error": n(Severity::Error), "warning": n(Severity::Warning), "info": n(Severity::Info)})
}

fn report(key: &str, status: &str, text: &str) -> TurnReport {
    TurnReport {
        status: status.into(),
        text: text.into(),
        steps: 0,
        input_tokens: 0,
        output_tokens: 0,
        compacted: false,
        approval: None,
        inbound_key: key.into(),
        events: Vec::new(),
    }
}

impl Daemon {
    pub fn open(bundle_dir: impl AsRef<Path>) -> Result<Self> {
        let bundle = Bundle::load(bundle_dir)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let tools = Box::new(DaemonTools::new(bundle.root().to_path_buf(), clock.clone()));
        Ok(Self {
            bundle,
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            sink: Arc::new(MemorySink::default()),
            tools,
            policy: PolicyEngine::default(),
        })
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.tools = Box::new(DaemonTools::new(
            self.bundle.root().to_path_buf(),
            clock.clone(),
        ));
        self.clock = clock;
        self
    }

    pub fn with_tools(mut self, tools: Box<dyn ToolExecutor>) -> Self {
        self.tools = tools;
        self
    }

    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    pub fn telemetry(&self) -> Vec<TelemetryEvent> {
        self.sink.events()
    }

    fn arc(&self) -> Result<ArcStore> {
        Ok(ArcStore::open_bundle(self.bundle.root())?)
    }

    pub fn inspect(&self) -> Value {
        let b = &self.bundle;
        let lane = |l: LaneName| {
            let lane = b.agent.lane(l);
            json!({"provider": lane.provider, "model": lane.model, "complete": lane.is_complete()})
        };
        json!({
            "agent": b.agent.name,
            "engine_marker": b.meta.as_ref().and_then(|m| m.engine.clone()),
            "lanes": {"outward": lane(LaneName::Outward), "inner": lane(LaneName::Inner)},
            "senses": b.agent.enabled_senses(),
            "psyche": b.psyche.iter().map(|p| p.name).collect::<Vec<_>>(),
            "habits": b.habits.iter().map(|h| h.title.clone()).collect::<Vec<_>>(),
            "skills": b.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            "tasks": b.tasks,
            "diagnostics": b.diagnostics(),
        })
    }

    pub fn status(&self) -> Result<Value> {
        let db = bundle_db_path(self.bundle.root());
        let mut records = serde_json::Map::new();
        if db.exists() {
            let arc = self.arc()?;
            for kind in TYPED_KINDS {
                records.insert((*kind).into(), json!(arc.list(kind)?.len()));
            }
        }
        Ok(json!({
            "engine": {"name": ENGINE_NAME, "version": ENGINE_VERSION},
            "agent": self.bundle.agent.name,
            "ready": !self.bundle.has_errors(),
            "diagnostics": counts(self.bundle.diagnostics()),
            "state": {"db_present": db.exists(), "records": records},
            "lanes_complete": {
                "outward": self.bundle.agent.outward.is_complete(),
                "inner": self.bundle.agent.inner.is_complete(),
            },
        }))
    }

    pub fn doctor(&self) -> Value {
        let diagnostics = self.bundle.diagnostics();
        let checks = vec![
            json!({"check": "bundle_loads", "ok": true}),
            json!({"check": "outward_lane_complete", "ok": self.bundle.agent.outward.is_complete()}),
            json!({"check": "inner_lane_complete", "ok": self.bundle.agent.inner.is_complete()}),
            json!({"check": "no_blocking_diagnostics", "ok": !self.bundle.has_errors()}),
        ];
        let ok = checks.iter().all(|c| c["ok"] == json!(true));
        json!({"ok": ok, "checks": checks, "diagnostics": diagnostics, "summary": counts(diagnostics)})
    }

    pub fn migrate_arc(&self) -> Result<ImportReceipt> {
        Ok(import_v1_arc(self.bundle.root(), &self.arc()?)?)
    }

    fn history_path(&self, session: &str) -> PathBuf {
        self.bundle
            .root()
            .join("state")
            .join("sessions")
            .join(format!("{}.history.json", sanitize(session)))
    }

    fn load_history(&self, session: &str) -> Result<Vec<Message>> {
        let path = self.history_path(session);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| DaemonError::History {
                path,
                detail: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(DaemonError::History {
                path,
                detail: e.to_string(),
            }),
        }
    }

    fn save_history(&self, session: &str, history: &[Message]) -> Result<()> {
        let path = self.history_path(session);
        let fail = |detail: String| DaemonError::History {
            path: path.clone(),
            detail,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| fail(e.to_string()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string(history).map_err(|e| fail(e.to_string()))?;
        std::fs::write(&tmp, text).map_err(|e| fail(e.to_string()))?;
        std::fs::rename(&tmp, &path).map_err(|e| fail(e.to_string()))
    }

    fn hooks(&self) -> Result<Hooks> {
        let path = self.bundle.root().join("hooks.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => Hooks::from_json(&text, self.redactor.clone())
                .map_err(|e| DaemonError::Hooks(e.to_string())),
            Err(_) => Ok(Hooks::empty()),
        }
    }

    fn lane_model(&self, lane: LaneName) -> Result<String> {
        let l = self.bundle.agent.lane(lane);
        match (&l.provider, &l.model) {
            (Some(_), Some(model)) => Ok(model.clone()),
            _ => Err(DaemonError::LaneIncomplete(lane.as_str().into())),
        }
    }

    fn budget(&self, max_tokens: u32) -> ContextBudget {
        let ctx = &self.bundle.agent.context;
        ContextBudget::from_settings(
            ctx.max_tokens.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            max_tokens,
            ctx,
        )
    }

    fn turn_config(&self, req: &TurnRequest, model: &str, history: &[Message]) -> TurnConfig {
        let mut cfg = TurnConfig::new(
            &self.bundle.agent.name,
            &req.session,
            req.lane.as_str(),
            model,
        );
        cfg.trust = req.trust;
        let input = ouro_mind::PromptInput::new(
            &self.bundle,
            STATIC_INSTRUCTIONS,
            self.tools.descriptors(),
            history,
            self.budget(cfg.max_tokens),
        );
        cfg.system = ouro_mind::assemble(&input).system;
        if cfg.system.is_empty() {
            cfg.system
                .push(SystemBlock::cached(ouro_mind::prompt::stable_system_text(
                    &self.bundle,
                    STATIC_INSTRUCTIONS,
                )));
        }
        cfg
    }

    /// Runs one journaled turn: inbound journal, turn attempt, optional compaction, the turn
    /// loop, then durable history.
    pub fn run_turn(&self, req: &TurnRequest, model: &dyn ModelExecutor) -> Result<TurnReport> {
        if self.bundle.has_errors() {
            return Err(DaemonError::BundleNotReady(
                self.bundle
                    .diagnostics()
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .cloned()
                    .collect(),
            ));
        }
        let model_name = self.lane_model(req.lane)?;
        let arc = self.arc()?;
        let now = self.clock.now_ms();
        let key = req
            .inbound_key
            .clone()
            .unwrap_or_else(|| format!("cli:{}:{now}", sanitize(&req.session)));
        let payload = json!({"session": req.session, "message": req.message});
        arc.record_inbound(
            &InboundEvent {
                transport: "cli",
                idempotency_key: &key,
                payload: &payload,
            },
            now,
        )?;
        match arc.begin_turn(&key, MAX_TURN_ATTEMPTS, now)? {
            TurnStart::Started { .. } => {}
            TurnStart::AlreadyRunning => return Ok(report(&key, "in_progress", "")),
            TurnStart::AlreadyCompleted => {
                return Ok(report(
                    &key,
                    "duplicate",
                    "already handled; the model was not called again",
                ));
            }
            TurnStart::Exhausted { attempts } => {
                return Ok(report(
                    &key,
                    "abandoned",
                    &format!("gave up after {attempts} attempts"),
                ));
            }
        }
        match self.attempt(req, &model_name, &arc, model, &key) {
            Ok(r) => {
                arc.complete_turn(&key)?;
                Ok(r)
            }
            Err(e) => {
                arc.fail_turn(&key, &e.to_string(), MAX_TURN_ATTEMPTS)?;
                Err(e)
            }
        }
    }

    fn attempt(
        &self,
        req: &TurnRequest,
        model_name: &str,
        arc: &ArcStore,
        model: &dyn ModelExecutor,
        key: &str,
    ) -> Result<TurnReport> {
        let mut history = self.load_history(&req.session)?;
        let cfg = self.turn_config(req, model_name, &history);
        let hooks = self.hooks()?;
        let cancel = CancelToken::new();
        let compactor = Compactor::new(
            model,
            self.tools.as_ref(),
            CompactionConfig::new(&cfg.lane, &cfg.model, self.budget(cfg.max_tokens)),
        );
        let tool_ctx = ToolContext {
            bundle_id: cfg.bundle_id.clone(),
            session_id: cfg.session_id.clone(),
            trust: cfg.trust,
            approved: false,
            subagent_depth: 0,
        };
        let transcripts = FileTranscriptSink::for_bundle(self.bundle.root());
        let mut ctx = CompactionContext::new(&tool_ctx, &transcripts);
        ctx.overhead_tokens = estimate_tokens(&[Message::user_text(
            cfg.system
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>(),
        )]);
        let compaction = compactor.compact(&mut history, &ctx)?;
        let rng = OsRng;
        let deps = self.deps(model, &hooks, arc, &cancel, &rng);
        ouro_core::turn::session_start(&deps, &cfg);
        let outcome = run_turn(&deps, &cfg, &mut history, Message::user_text(&req.message))?;
        self.save_history(&req.session, &history)?;
        Ok(self.render(key, outcome, compaction.triggered))
    }

    fn deps<'a>(
        &'a self,
        model: &'a dyn ModelExecutor,
        hooks: &'a Hooks,
        arc: &'a ArcStore,
        cancel: &'a CancelToken,
        rng: &'a OsRng,
    ) -> TurnDeps<'a> {
        TurnDeps {
            model,
            tools: self.tools.as_ref(),
            hooks,
            policy: &self.policy,
            approvals: arc,
            telemetry: self.sink.as_ref(),
            redactor: self.redactor.as_ref(),
            clock: self.clock.as_ref(),
            rng,
            cancel,
        }
    }

    fn render(&self, key: &str, outcome: TurnOutcome, compacted: bool) -> TurnReport {
        let mut r = report(key, "", "");
        r.compacted = compacted;
        r.events = self.sink.names();
        let set_usage = |r: &mut TurnReport, u: &ouro_core::Usage| {
            r.input_tokens = u.input_tokens;
            r.output_tokens = u.output_tokens;
        };
        match outcome {
            TurnOutcome::Completed {
                text,
                steps,
                usage,
                truncated,
            } => {
                r.status = if truncated {
                    "completed_truncated"
                } else {
                    "completed"
                }
                .into();
                r.text = text;
                r.steps = steps;
                set_usage(&mut r, &usage);
            }
            TurnOutcome::AwaitingApproval(c) => {
                r.status = "awaiting_approval".into();
                r.approval = Some(json!({
                    "checkpoint_id": c.id, "digest": c.digest, "tool": c.tool_call.name,
                    "arguments": c.tool_call.input, "expires_at_ms": c.expires_at_ms,
                    "min_approver_trust": c.min_approver_trust,
                }));
            }
            TurnOutcome::LoopBroken { reason, usage } => {
                r.status = "loop_broken".into();
                r.text = reason.to_string();
                set_usage(&mut r, &usage);
            }
            TurnOutcome::Cancelled => r.status = "cancelled".into(),
            TurnOutcome::BudgetExceeded { usage } => {
                r.status = "budget_exceeded".into();
                set_usage(&mut r, &usage);
            }
            TurnOutcome::TimedOut { usage } => {
                r.status = "timed_out".into();
                set_usage(&mut r, &usage);
            }
        }
        r
    }

    /// Resumes a turn suspended on a digest-bound approval.
    pub fn resume(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
    ) -> Result<TurnReport> {
        let model_name = self.lane_model(req.lane)?;
        let arc = self.arc()?;
        let mut history = self.load_history(&req.session)?;
        if history.is_empty() {
            return Err(DaemonError::NoPendingApproval(req.session.clone()));
        }
        let cfg = self.turn_config(req, &model_name, &history);
        let hooks = self.hooks()?;
        let cancel = CancelToken::new();
        let rng = OsRng;
        let deps = self.deps(model, &hooks, &arc, &cancel, &rng);
        let outcome = resume_turn(&deps, &cfg, &mut history, answer)?;
        self.save_history(&req.session, &history)?;
        Ok(self.render("resume", outcome, false))
    }
}

/// Maps a lane's provider name and a credential to adapter settings.
pub fn provider_settings(provider: &str, credential: &str) -> Result<ProviderSettings> {
    match provider {
        "anthropic" => Ok(ProviderSettings::Anthropic(AnthropicConfig::new(
            credential,
        ))),
        "openai" | "openai-compat" => Ok(ProviderSettings::OpenAiCompatible(
            OpenAiCompatConfig::openai(credential),
        )),
        "openai-codex" => Ok(ProviderSettings::OpenAiResponses(ResponsesConfig::openai(
            credential,
        ))),
        "minimax" => Ok(ProviderSettings::OpenAiCompatible(
            OpenAiCompatConfig::minimax(credential, None),
        )),
        "github-copilot" | "copilot" => {
            Ok(ProviderSettings::Copilot(CopilotConfig::new(credential)))
        }
        other => Err(DaemonError::UnsupportedProvider(other.into())),
    }
}
