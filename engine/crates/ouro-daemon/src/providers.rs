//! Lane provider resolution: maps `agent.json` lane selection + opt-in `providerFallback` into
//! a concrete [`ModelExecutor`] (with automatic Copilot GitHub OAuth token exchange and
//! single-lane mid-stream failover), and keeps one executor per lane in a
//! [`LaneExecutorRegistry`] so every request runs on its own lane's provider. Cross-lane fallback
//! is strictly forbidden.

use crate::credentials::{self, CredentialLookup, CredentialManager, SECOND_COPILOT};
use crate::models::SwitchError;
use crate::signed_in::SignedIn;
use crate::synthetic::{SYNTHETIC_PROVIDER, SyntheticModel};
use crate::{DaemonError, Result};
use ouro_core::telemetry::{Level, NullSink, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream, NotYet, OsRng,
};
use ouro_mind::{AgentConfig, Diagnostic, LaneName, RepairActor, Severity};
use ouro_providers::{
    AnthropicConfig, BuildContext, CopilotConfig, CopilotProvider, FailoverChain, FailoverEntry,
    HttpTransport, OpenAiCompatConfig, ProviderSettings, ResponsesConfig, RetryPolicy,
    RetryingExecutor, Sleeper, ThreadSleeper, TransportConfig, UreqTransport, build_executor,
    is_retryable, is_sign_in_turned_away, model_catalog, retry_after_hint_ms,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

mod can_answer;
use can_answer::CanAnswer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackTarget {
    pub provider: String,
    pub model: String,
}

/// Told after the name of a model for which [`CredentialManager::billed_by_use`] holds.
pub(crate) const BILLED_BY_USE: &str = "is billed by use: whoever's API key it runs on, most likely your person, pays for every step you take, and each step sends this whole turn again.";

/// Maps a lane's provider name and a credential to adapter settings.
/// GitHub Copilot accepts either a plain token string (auto token exchange with direct bearer
/// fallback on 401/403/404) or a JSON credential payload `{"token"|"githubToken", "base_url"|"baseUrl",
/// "integration_id"?}` for direct GHE/enterprise/CLI bearer auth.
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
            let cfg = CopilotConfig::from_credential_str(credential).map_err(|e| {
                DaemonError::InvalidCredential {
                    provider: provider.into(),
                    detail: e.to_string(),
                }
            })?;
            Ok(ProviderSettings::Copilot(cfg))
        }
        other => Err(DaemonError::UnsupportedProvider(other.into())),
    }
}

/// Parses opt-in `providerFallback` entries for ONE lane from `agent.json`.
/// Never falls back between `outward` and `inner`.
pub fn parse_lane_fallbacks(agent: &AgentConfig, lane: LaneName) -> Vec<FallbackTarget> {
    let Some(cfg) = &agent.provider_fallback else {
        return Vec::new();
    };
    if cfg.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let key = lane.as_str();
    let list = cfg
        .get(key)
        .or_else(|| cfg.pointer(&format!("/chains/{key}")))
        .and_then(Value::as_array);
    let Some(items) = list else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let provider = item.get("provider").and_then(Value::as_str)?.trim();
            let model = item.get("model").and_then(Value::as_str)?.trim();
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            Some(FallbackTarget {
                provider: provider.to_string(),
                model: model.to_string(),
            })
        })
        .collect()
}

/// A lane whose every backup model signs in to the same provider as its own model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SharedSignIn {
    pub lane: &'static str,
    pub provider: String,
}

impl SharedSignIn {
    pub fn says(&self) -> String {
        format!(
            "Every backup model of the {} lane signs in to {}, as its own model does, so none of them can answer if {} turns the agent away",
            self.lane, self.provider, self.provider
        )
    }
}

/// The lanes whose backups all go down with their own model's sign-in. A lane with no backup
/// isn't one.
pub fn backups_on_the_same_sign_in(agent: &AgentConfig) -> Vec<SharedSignIn> {
    let signs_in_as = |provider: &str| {
        if credentials::is_copilot(provider) {
            "github-copilot".to_string()
        } else {
            provider.to_string()
        }
    };
    [LaneName::Outward, LaneName::Inner]
        .into_iter()
        .filter_map(|lane| {
            let provider = signs_in_as(agent.lane(lane).provider.as_deref()?);
            let backups = parse_lane_fallbacks(agent, lane);
            let all_share = provider != SYNTHETIC_PROVIDER
                && !backups.is_empty()
                && backups.iter().all(|b| signs_in_as(&b.provider) == provider);
            all_share.then(|| SharedSignIn {
                lane: lane.as_str(),
                provider,
            })
        })
        .collect()
}

fn build_one(
    provider: &str,
    creds: &Arc<CredentialManager>,
    lookup: &CredentialLookup,
    ctx: &BuildContext,
) -> Result<Arc<dyn ModelExecutor>> {
    if provider == SYNTHETIC_PROVIDER {
        return Ok(Arc::new(SyntheticModel));
    }
    let build = ctx.clone();
    let made = SignedIn::new(provider, creds, lookup, ctx, move |settings| {
        build_executor(settings, &build)
    })?;
    Ok(Arc::new(made))
}

/// `lookup` without its inline secret, which belongs only to the provider it was given for.
pub(crate) fn lookup_without_inline(lookup: &CredentialLookup) -> CredentialLookup {
    CredentialLookup {
        inline: None,
        allow_env_fallback: lookup.allow_env_fallback,
        env_override: lookup.env_override.clone(),
    }
}

/// Builds the executor for one lane from `agent.json` + resolved credentials,
/// wrapping in a single-lane [`FailoverChain`] only when opt-in `providerFallback` is configured.
pub fn build_lane_executor(
    agent: &AgentConfig,
    lane: LaneName,
    creds: &Arc<CredentialManager>,
    lookup: &CredentialLookup,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
) -> Result<Arc<dyn ModelExecutor>> {
    let selected = agent.lane(lane);
    let (Some(primary_provider), Some(primary_model)) = (&selected.provider, &selected.model)
    else {
        return Err(DaemonError::LaneIncomplete(lane.as_str().into()));
    };
    let ctx = BuildContext {
        transport,
        clock: clock.clone(),
        sink: sink.clone(),
    };
    let primary_exec = build_one(primary_provider, creds, lookup, &ctx)?;
    let fallbacks = parse_lane_fallbacks(agent, lane);
    // Fallback entries never use an inline primary credential meant only for the primary provider.
    let fallback_lookup = lookup_without_inline(lookup);
    let mut entries = vec![FailoverEntry::new(
        lane.as_str(),
        primary_provider,
        primary_model,
        primary_exec,
    )];
    for target in fallbacks {
        if let Ok(exec) = build_one(&target.provider, creds, &fallback_lookup, &ctx) {
            entries.push(FailoverEntry::new(
                lane.as_str(),
                &target.provider,
                &target.model,
                exec,
            ));
        }
    }
    let models: Arc<dyn ModelExecutor> = if entries.len() == 1 {
        entries.remove(0).executor
    } else {
        let chain = FailoverChain::new(lane.as_str(), entries, sink.clone(), clock.clone())
            .map_err(|e| DaemonError::Turn(ouro_core::turn::TurnError::Model(e)))?;
        Arc::new(chain)
    };
    Ok(Arc::new(waiting(
        models,
        clock,
        Arc::new(ThreadSleeper),
        sink,
    )))
}

/// `models`, waiting out a rate limit or an outage as long as a turn may.
fn waiting(
    models: Arc<dyn ModelExecutor>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    sink: Arc<dyn TelemetrySink>,
) -> RetryingExecutor {
    RetryingExecutor::new(
        models,
        RetryPolicy::default(),
        clock,
        Arc::new(OsRng),
        sleeper,
        sink,
    )
}

/// One model executor per lane, so each request runs on the provider its own lane names.
///
/// The inner lane uses the outward executor only when it has none of its own (the inner lane is
/// not configured). A configured lane never borrows the other lane's provider.
#[derive(Clone)]
pub struct LaneExecutorRegistry {
    outward: Arc<dyn ModelExecutor>,
    inner: Option<Arc<dyn ModelExecutor>>,
}

impl LaneExecutorRegistry {
    /// A registry whose inner lane falls back to `outward` until [`Self::with_inner`] sets one.
    pub fn new(outward: Arc<dyn ModelExecutor>) -> Self {
        Self {
            outward,
            inner: None,
        }
    }

    #[must_use]
    pub fn with_inner(mut self, inner: Arc<dyn ModelExecutor>) -> Self {
        self.inner = Some(inner);
        self
    }

    /// The executor for `lane`.
    pub fn executor(&self, lane: LaneName) -> Arc<dyn ModelExecutor> {
        match lane {
            LaneName::Outward => Arc::clone(&self.outward),
            LaneName::Inner => Arc::clone(self.inner.as_ref().unwrap_or(&self.outward)),
        }
    }
}

/// The lanes a turn starts on now: the `agent.json` lanes and, for each lane whose provider or
/// `providerFallback` chain changed since the daemon started, the executor built for it. A lane
/// without one runs on the executor its caller hands the turn, which serves any model of its
/// provider, since adapters send each request's own model.
#[derive(Clone)]
pub(crate) struct LiveLanes {
    pub(crate) agent: AgentConfig,
    outward: Option<Arc<dyn ModelExecutor>>,
    inner: Option<Arc<dyn ModelExecutor>>,
    can_answer: Arc<CanAnswer>,
}

impl LiveLanes {
    pub(crate) fn new(agent: AgentConfig) -> Self {
        Self {
            agent,
            outward: None,
            inner: None,
            can_answer: Arc::default(),
        }
    }

    /// The lanes as they are now.
    pub(crate) fn current(lanes: &Mutex<Arc<Self>>) -> Arc<Self> {
        Arc::clone(&lanes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// What is known of whether a new outward reply gets an answer.
    pub(crate) fn can_answer(&self) -> &CanAnswer {
        &self.can_answer
    }

    /// Where a call on `lane` notes how it went. `None` when that says nothing about a new outward
    /// reply, because the inner lane asks others than the outward one does.
    pub(crate) fn notes_of(&self, lane: LaneName) -> Option<&CanAnswer> {
        let (outward, inner) = (
            self.agent.lane(LaneName::Outward),
            self.agent.lane(LaneName::Inner),
        );
        let same_chain = (&outward.provider, &outward.model) == (&inner.provider, &inner.model)
            && parse_lane_fallbacks(&self.agent, LaneName::Outward)
                == parse_lane_fallbacks(&self.agent, LaneName::Inner);
        let speaks = lane == LaneName::Outward || !inner.is_complete() || same_chain;
        speaks.then_some(&*self.can_answer)
    }

    /// Notes whether `lane`'s credential can be read yet. Each lane reads its own, so only the
    /// outward one's counts.
    pub(crate) fn looked(&self, lane: LaneName, unread: Option<&NotYet>, now_ms: u64) {
        if lane == LaneName::Outward {
            self.can_answer.looked(unread, now_ms);
        }
    }

    /// These lanes with the outward one on `executor`.
    #[cfg(test)]
    pub(crate) fn on_outward(&self, executor: Arc<dyn ModelExecutor>) -> Self {
        Self {
            agent: self.agent.clone(),
            outward: Some(executor),
            inner: self.inner.clone(),
            can_answer: Arc::default(),
        }
    }

    /// What was known, for as long as the outward lane stays on `now`.
    fn known_on(&self, now: &Option<Arc<dyn ModelExecutor>>) -> Arc<CanAnswer> {
        let same = match (&self.outward, now) {
            (None, None) => true,
            (Some(was), Some(now)) => Arc::ptr_eq(was, now),
            _ => false,
        };
        if same {
            Arc::clone(&self.can_answer)
        } else {
            Arc::default()
        }
    }

    /// The executor built for `lane` since the daemon started, if its own was replaced. An
    /// inner lane that `agent.json` leaves out runs on the outward lane's.
    pub(crate) fn executor(&self, lane: LaneName) -> Option<Arc<dyn ModelExecutor>> {
        match lane {
            LaneName::Inner if self.agent.lane(LaneName::Inner).is_complete() => self.inner.clone(),
            _ => self.outward.clone(),
        }
    }

    /// These lanes once `agent.json` says `configured`. A lane keeps its executor while its
    /// provider stays and no fallback chain names its model; otherwise it gets one from `build`.
    pub(crate) fn edited(
        &self,
        configured: &AgentConfig,
        build: impl Fn(LaneName) -> Arc<dyn ModelExecutor>,
    ) -> Self {
        let next = |lane: LaneName, kept: &Option<Arc<dyn ModelExecutor>>| {
            let (was, now) = (self.agent.lane(lane), configured.lane(lane));
            let chains = (
                parse_lane_fallbacks(&self.agent, lane),
                parse_lane_fallbacks(configured, lane),
            );
            let same_chain = chains.0.is_empty() && chains.1.is_empty()
                || chains.0 == chains.1 && was.model == now.model;
            if was.provider == now.provider && same_chain {
                kept.clone()
            } else if now.is_complete() {
                Some(build(lane))
            } else {
                None
            }
        };
        let outward = next(LaneName::Outward, &self.outward);
        let can_answer = if self.agent.outward == configured.outward {
            self.known_on(&outward)
        } else {
            Arc::default()
        };
        Self {
            agent: configured.clone(),
            outward,
            inner: next(LaneName::Inner, &self.inner),
            can_answer,
        }
    }

    /// Whether `lane` asks `provider`, first or as a fallback. The second Copilot sign-in belongs to
    /// every lane that asks Copilot.
    pub(crate) fn uses(&self, lane: LaneName, provider: &str) -> bool {
        let configured = self.agent.lane(lane);
        let asks = |name: &str| {
            name == provider || (provider == SECOND_COPILOT && credentials::is_copilot(name))
        };
        configured.is_complete()
            && (configured.provider.as_deref().is_some_and(asks)
                || parse_lane_fallbacks(&self.agent, lane)
                    .iter()
                    .any(|target| asks(&target.provider)))
    }

    /// The same lanes, with the new executor `build` gives for each one that uses `provider`. One it
    /// gives none for stays as it is.
    pub(crate) fn rebuilt_for(
        &self,
        provider: &str,
        build: impl Fn(LaneName) -> Option<Arc<dyn ModelExecutor>>,
    ) -> Self {
        let next = |lane: LaneName, kept: &Option<Arc<dyn ModelExecutor>>| {
            let new = self.uses(lane, provider).then(|| build(lane)).flatten();
            new.or_else(|| kept.clone())
        };
        let outward = next(LaneName::Outward, &self.outward);
        Self {
            agent: self.agent.clone(),
            can_answer: self.known_on(&outward),
            outward,
            inner: next(LaneName::Inner, &self.inner),
        }
    }
}

/// Whether one executor can serve both lanes without borrowing a provider: both lanes name the
/// same provider (adapters send each request's own model) and neither has a `providerFallback`
/// chain, because a chain is bound to the lane it was built for.
pub fn lanes_share_executor(agent: &AgentConfig) -> bool {
    let outward = agent.lane(LaneName::Outward);
    outward.provider.is_some()
        && outward.provider == agent.lane(LaneName::Inner).provider
        && parse_lane_fallbacks(agent, LaneName::Outward).is_empty()
        && parse_lane_fallbacks(agent, LaneName::Inner).is_empty()
}

// 5 s: harness-small-fixes lane 2026-12-23, short beside the 2 min a vault took to open after a
// restart that day; guess, and the vault itself is read at most every 30 s.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// An executor built from `agent.json` and stored credentials on its first request, then cached.
/// A build that fails answers that request with the reason (`lane_executor_unavailable`) and is
/// tried again on the next one. While the credential store can't be read, as after a restart
/// before the vault opens, [`ModelExecutor::not_yet`] says so and turns wait to start.
pub struct DeferredLaneExecutor {
    lane: LaneName,
    agent: AgentConfig,
    creds: Arc<CredentialManager>,
    lookup: CredentialLookup,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    built: Mutex<Built>,
}

#[derive(Default)]
struct Built {
    executor: Option<Arc<dyn ModelExecutor>>,
    /// When the credential store last couldn't be read, so waiting turns share one look.
    unread: Option<(Instant, &'static str, String)>,
}

impl DeferredLaneExecutor {
    pub fn new(
        lane: LaneName,
        agent: AgentConfig,
        creds: Arc<CredentialManager>,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            lane,
            agent,
            creds,
            lookup: CredentialLookup::default(),
            clock,
            sink,
            built: Mutex::default(),
        }
    }

    /// Looks this lane's credential up the way `lookup` says (`--allow-env`). Its inline secret
    /// is never used: that belongs to the lane it was given for.
    #[must_use]
    pub fn with_lookup(mut self, lookup: &CredentialLookup) -> Self {
        self.lookup = lookup_without_inline(lookup);
        self
    }

    fn provider(&self) -> String {
        let provider = &self.agent.lane(self.lane).provider;
        provider.clone().unwrap_or_default()
    }

    fn executor(&self) -> Result<Arc<dyn ModelExecutor>> {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(exec) = &built.executor {
            return Ok(Arc::clone(exec));
        }
        if let Some((at, backend, why)) = &built.unread
            && at.elapsed() < LOOK_AGAIN
        {
            return Err(DaemonError::CredentialUnreadable {
                provider: self.provider(),
                backend,
                why: why.clone(),
            });
        }
        let transport: Arc<dyn HttpTransport> =
            Arc::new(UreqTransport::new(&TransportConfig::default()));
        let made = build_lane_executor(
            &self.agent,
            self.lane,
            &self.creds,
            &self.lookup,
            transport,
            Arc::clone(&self.clock),
            Arc::clone(&self.sink),
        );
        let was_unread = built.unread.take().is_some();
        match &made {
            Ok(exec) => built.executor = Some(Arc::clone(exec)),
            Err(error) => {
                if let DaemonError::CredentialUnreadable { backend, why, .. } = error {
                    built.unread = Some((Instant::now(), backend, why.clone()));
                    // A wait is told once.
                    if !was_unread {
                        self.unavailable(error);
                    }
                }
            }
        }
        made
    }

    fn unavailable(&self, error: &DaemonError) {
        self.sink.emit(
            TelemetryEvent::new(
                "daemon",
                "lane_executor_unavailable",
                Level::Warn,
                self.clock.now_ms(),
            )
            .attr("lane", self.lane.as_str())
            .attr("error", error.to_string()),
        );
    }
}

impl ModelExecutor for DeferredLaneExecutor {
    fn not_yet(&self) -> Option<NotYet> {
        match self.executor() {
            Err(DaemonError::CredentialUnreadable { provider, why, .. }) => {
                Some(NotYet { provider, why })
            }
            _ => None,
        }
    }

    fn worth_asking(&self) -> bool {
        let built = match self.built.try_lock() {
            Ok(built) => built,
            Err(TryLockError::Poisoned(built)) => built.into_inner(),
            // Another turn is reading the credential, which can take long.
            Err(TryLockError::WouldBlock) => return false,
        };
        !(built.unread.as_ref()).is_some_and(|(at, ..)| at.elapsed() < LOOK_AGAIN)
    }

    fn cached_token_expiry_ms(&self) -> Option<u64> {
        let built = self.built.lock().ok()?;
        built.executor.as_ref()?.cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        let executor = self.executor().map_err(|error| {
            if !matches!(error, DaemonError::CredentialUnreadable { .. }) {
                self.unavailable(&error);
            }
            let why = format!("lane `{}` cannot run: {error}", self.lane.as_str());
            match error {
                DaemonError::CredentialRequired { provider }
                | DaemonError::InvalidCredential { provider, .. } => {
                    ModelError::SignInMissing { provider, why }
                }
                _ => ModelError::Invalid(why),
            }
        })?;
        executor.complete(request, cancel)
    }
}

/// The providers `ouro auth` and `ouro use` take for an agent on ouro-v2. The engine knows a few
/// other names, which only `ouro-v2` takes.
pub const OURO_PROVIDERS: [&str; 4] = ["anthropic", "openai-codex", "github-copilot", "minimax"];

/// The command that stores a new `provider` credential for `agent`.
pub fn sign_in(agent: &str, provider: &str) -> String {
    if OURO_PROVIDERS.contains(&provider) {
        format!("`ouro auth --agent {agent} --provider {provider}`")
    } else if provider == SECOND_COPILOT {
        format!(
            "`ouro-v2 auth --agent {agent} --provider github-copilot --second --credential-stdin`"
        )
    } else {
        format!("`ouro-v2 auth --agent {agent} --provider {provider} --credential-stdin`")
    }
}

/// How many of a provider's models a `model_not_offered` finding names.
const NAMED_OFFERED_MODELS: usize = 12;

/// Diagnoses unusable stored primary credentials and models their provider does not offer.
/// A provider that cannot be reached or lists nothing is not evidence that a model is gone.
/// `known_as` is the agent as `ouro --agent` takes it ([`ouro_core::ouro_cli::agent_word`]).
pub fn model_offer_diagnostics(
    known_as: &str,
    agent: &AgentConfig,
    creds: &Arc<CredentialManager>,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
) -> Vec<Diagnostic> {
    let ctx = BuildContext {
        transport,
        clock,
        sink: Arc::new(NullSink),
    };
    type Offer = std::result::Result<Option<(String, Vec<String>)>, &'static str>;
    let mut offered: HashMap<String, Offer> = HashMap::new();
    let mut out = Vec::new();
    for lane in [LaneName::Outward, LaneName::Inner] {
        let selected = agent.lane(lane);
        let primary = selected.provider.clone().zip(selected.model.clone());
        let fallbacks = parse_lane_fallbacks(agent, lane)
            .into_iter()
            .map(|t| (t.provider, t.model));
        for (i, (provider, model)) in primary.into_iter().chain(fallbacks).enumerate() {
            if provider == SYNTHETIC_PROVIDER {
                continue;
            }
            let listing = offered.entry(provider.clone()).or_insert_with(|| {
                let signed_in =
                    asked_with(&provider, creds, &ctx).map_err(|error| match error {
                        DaemonError::CredentialRequired { .. } => "is missing",
                        DaemonError::CredentialUnreadable { .. } => "could not be read",
                        _ => "is invalid or the provider is unsupported",
                    })?;
                Ok(signed_in
                    .ask(|settings| model_catalog(settings.clone(), &ctx)?.offered())
                    .ok()
                    .filter(|(_, ids)| !ids.is_empty()))
            });
            let (url, ids) = match listing {
                Ok(Some(offer)) => offer,
                Err(why) if i == 0 => {
                    out.push(Diagnostic::new(
                        Severity::Error,
                        match *why {
                            "is missing" => "lane_credential_not_stored",
                            "could not be read" => "lane_credential_unreadable",
                            _ => "lane_credential_unavailable",
                        },
                        format!("the `{}` lane's stored `{provider}` credential {why}", lane.as_str()),
                        RepairActor::AgentRunnable,
                        match *why {
                            "is missing" => {
                                format!("sign in: {}", sign_in(known_as, &provider))
                            }
                            "could not be read" => format!(
                                "unlock this machine's credential store, or sign in again: {}",
                                sign_in(known_as, &provider)
                            ),
                            _ => format!(
                                "sign in again: {}, or move the lane to another provider: `ouro use --agent {} --lane {} --provider <provider> --model <model>`",
                                sign_in(known_as, &provider),
                                known_as,
                                lane.as_str()
                            ),
                        },
                    ));
                    continue;
                }
                _ => continue,
            };
            let last = |id: &str| id.rsplit('/').next().unwrap_or(id).to_ascii_lowercase();
            if ids.iter().any(|id| last(id) == last(&model)) {
                continue;
            }
            let lane = lane.as_str();
            let (which, pick) = if i == 0 {
                (
                    "model",
                    format!(
                        "pick a model it offers (`ouro models --agent {} --use <model> --lane {lane}` lists them and moves the lane)",
                        known_as
                    ),
                )
            } else {
                (
                    "fallback model",
                    "change that `providerFallback` entry to a model it offers".to_string(),
                )
            };
            let more = ids.len().saturating_sub(NAMED_OFFERED_MODELS);
            let tail = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            let named = ids[..ids.len().min(NAMED_OFFERED_MODELS)].join(", ");
            out.push(Diagnostic::new(
                Severity::Error,
                "model_not_offered",
                format!(
                    "the `{lane}` lane's {which} `{model}` is not offered by `{provider}` at {url}, so every turn on it fails; it offers {}: {named}{tail}",
                    ids.len()
                ),
                RepairActor::HumanChoice,
                format!(
                    "{pick}, or point the `{provider}` credential at an endpoint that offers `{model}`"
                ),
            ));
        }
    }
    out
}

/// One model in a lane's chain, called live by `doctor --probe` and `models --test`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneProbe {
    pub lane: &'static str,
    pub provider: String,
    pub model: String,
    /// `false` for the lane's own model, `true` for a `providerFallback` entry.
    pub fallback: bool,
    /// How long it took to answer, or why it didn't.
    pub answered: std::result::Result<u64, Unanswered>,
}

/// Why a probed model didn't answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unanswered {
    pub why: String,
    pub cause: Silence,
}

/// What kept a probed model from answering, as far as it decides whether a turn goes on to the
/// lane's next model ([`LaneProbe::turn_goes_on`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Silence {
    /// It was never asked: its credential is missing, unreadable or malformed.
    NotBuilt,
    /// The check could not connect to the provider.
    Unreachable,
    /// It was still rate limited or unavailable after the waits its caller makes, or it asked for
    /// a longer one.
    Busy,
    /// Its account has no quota or credit left.
    OutOfQuota,
    /// The provider doesn't offer the model.
    NotOffered,
    /// The provider refused the credential.
    SignInRefused,
    /// Anything else, such as a request it takes for invalid.
    Refused,
}

impl From<&ModelError> for Silence {
    fn from(error: &ModelError) -> Self {
        match error {
            ModelError::Unreachable(_) => Self::Unreachable,
            e if is_retryable(e) => Self::Busy,
            ModelError::QuotaExhausted(_) => Self::OutOfQuota,
            ModelError::UnsupportedModel(_) => Self::NotOffered,
            ModelError::SignInRefused { .. } => Self::SignInRefused,
            _ => Self::Refused,
        }
    }
}

impl LaneProbe {
    /// Whether a turn that finds this model silent asks the lane's next one, as
    /// [`build_lane_executor`]'s chain does: a fallback that can't be built is left out of it,
    /// while a lane whose own model can't be built has no chain.
    pub fn turn_goes_on(&self) -> bool {
        match &self.answered {
            Ok(_) => false,
            Err(e) => match e.cause {
                Silence::NotBuilt => self.fallback,
                Silence::Unreachable
                | Silence::Busy
                | Silence::OutOfQuota
                | Silence::SignInRefused
                | Silence::NotOffered => true,
                Silence::Refused => false,
            },
        }
    }

    pub fn network_fix(&self, agent: &str) -> String {
        format!(
            "check this machine's network connection and the address for {}, then run `ouro models --agent {agent} --test --lane {}`",
            self.provider, self.lane
        )
    }
}

/// Asks every model in each lane's chain (its own, then each `providerFallback` entry) one line
/// with a tiny token limit, so a chain that can't answer shows before a person needs it. Each
/// waits out a rate limit as a turn does, but reports a failed connection without retrying.
/// The requests run all at once, so the slowest sets how long this takes.
/// A model both lanes use is asked once. The synthetic provider is skipped, and so is a model
/// `wanted` turns down by its lane and provider.
pub fn probe_lane_models(
    agent: &AgentConfig,
    wanted: &dyn Fn(LaneName, &str) -> bool,
    creds: &Arc<CredentialManager>,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    redactor: &ouro_core::redact::SecretRedactor,
) -> Vec<LaneProbe> {
    let ctx = BuildContext {
        transport,
        clock: Arc::clone(&clock),
        sink: Arc::new(NullSink),
    };
    let mut chain = Vec::new();
    for lane in [LaneName::Outward, LaneName::Inner] {
        let selected = agent.lane(lane);
        let primary = selected.provider.clone().zip(selected.model.clone());
        let fallbacks = parse_lane_fallbacks(agent, lane)
            .into_iter()
            .map(|t| (t.provider, t.model));
        let models = primary.into_iter().chain(fallbacks).enumerate();
        chain.extend(
            models
                .filter(|(_, (provider, _))| {
                    provider != SYNTHETIC_PROVIDER && wanted(lane, provider)
                })
                .map(|(i, model)| (lane.as_str(), i > 0, model)),
        );
    }
    let ask = |(provider, model): &(String, String)| {
        let executor =
            build_one(provider, creds, &CredentialLookup::default(), &ctx).map_err(|e| {
                Unanswered {
                    why: redactor.redact(&e.to_string()),
                    cause: Silence::NotBuilt,
                }
            })?;
        let executor = waiting(
            executor,
            Arc::clone(&clock),
            Arc::clone(&sleeper),
            Arc::new(NullSink),
        )
        .for_probe();
        let mut request = ModelRequest::new(
            "probe",
            model,
            vec![ouro_core::Message::user_text("Reply with the word OK.")],
        );
        request.max_tokens = Some(16);
        ask_once(&executor, &request, clock.as_ref()).map_err(|e| Unanswered {
            why: redactor.redact(&e.to_string()),
            cause: Silence::from(&e),
        })
    };
    let models: BTreeSet<_> = chain.iter().map(|(_, _, model)| model).collect();
    let answers: BTreeMap<_, _> = std::thread::scope(|s| {
        let asked: Vec<_> = models
            .into_iter()
            .map(|model| (model, s.spawn(|| ask(model))))
            .collect();
        asked
            .into_iter()
            .filter_map(|(model, answer)| Some((model, answer.join().ok()?)))
            .collect()
    });
    chain
        .iter()
        .filter_map(|(lane, fallback, model)| {
            Some(LaneProbe {
                lane,
                provider: model.0.clone(),
                model: model.1.clone(),
                fallback: *fallback,
                answered: answers.get(model)?.clone(),
            })
        })
        .collect()
}

/// Sends `request` and reads the whole answer: how long it took.
fn ask_once(
    executor: &dyn ModelExecutor,
    request: &ModelRequest,
    clock: &dyn Clock,
) -> std::result::Result<u64, ModelError> {
    let began = clock.now_ms();
    executor
        .complete(request, &CancelToken::new())
        .and_then(ouro_core::collect_response)?;
    Ok(clock.now_ms().saturating_sub(began))
}

/// The most time moving to a new model may lose to a provider that is busy or failing: its failed
/// tries and the waits between them, over every lane together.
// 75 s: Claude 12-29, a per-minute rate limit resets within it with room for the tries, and `hatch` run from an agent's shell has the rest of that tool's 120 s for the answers; guess, not measured
const TEST_PATIENCE_MS: u64 = 75_000;

/// Asks `provider`'s `model` one short question with `lane`'s effort and thinking settings, on
/// the agent's stored credential and with no fallback, so only that model can answer. A provider
/// that is busy or failing is asked again while `lost_ms` stays within [`TEST_PATIENCE_MS`]; one
/// that can't be reached is not. How long the answer itself took, or the exact error.
#[allow(clippy::too_many_arguments)]
pub fn test_model(
    agent: &AgentConfig,
    lane: LaneName,
    provider: &str,
    model: &str,
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
    sleeper: &dyn Sleeper,
    lost_ms: &mut u64,
    redactor: &ouro_core::redact::SecretRedactor,
) -> std::result::Result<u64, SwitchError> {
    let failed = |e: String, cause, retry_after_ms| SwitchError::TestFailed {
        lane,
        error: redactor.redact(&e),
        cause,
        retry_after_ms,
    };
    let executor =
        build_one(provider, creds, &CredentialLookup::default(), ctx).map_err(|e| match e {
            DaemonError::CredentialRequired { provider } => SwitchError::NoCredential { provider },
            e => failed(e.to_string(), Silence::NotBuilt, None),
        })?;
    let request = test_request(agent, lane, model);
    let policy = RetryPolicy {
        max_wait_ms: TEST_PATIENCE_MS,
        ..RetryPolicy::default()
    };
    let clock = ctx.clock.as_ref();
    let mut retries = 0;
    loop {
        let began = clock.now_ms();
        let error = match ask_once(executor.as_ref(), &request, clock) {
            Ok(answered_ms) => return Ok(answered_ms),
            Err(error) => error,
        };
        *lost_ms += clock.now_ms().saturating_sub(began);
        let cause = Silence::from(&error);
        let wait = policy
            .wait_ms(&error, retries, *lost_ms, 0)
            .filter(|_| cause != Silence::Unreachable);
        let Some(wait) = wait else {
            let asked = retry_after_hint_ms(&error);
            return Err(failed(error.to_string(), cause, asked));
        };
        sleeper.sleep(wait, &CancelToken::new());
        *lost_ms += wait;
        retries += 1;
    }
}

/// One short question to `model`, with `lane`'s effort and thinking settings.
fn test_request(agent: &AgentConfig, lane: LaneName, model: &str) -> ModelRequest {
    let settings = agent.lane(lane);
    let mut request = ModelRequest::new(
        lane.as_str(),
        model,
        vec![ouro_core::Message::user_text("Reply with the word OK.")],
    );
    // 4096 tokens: Copilot agent 12-22, room for a high effort's thinking before a one-word answer; guess, not measured
    request.max_tokens = Some(settings.max_tokens.unwrap_or(4096).min(4096));
    request.effort = settings.effort;
    request.thinking = settings.thinking.clone();
    request
}

/// Asks each Copilot model in the lanes' chains one short question, and web search one query, with
/// the agent's second sign-in only, even while the first works. The credential manager then knows
/// how GitHub took it, as for a turn. Each one of `asked` has `answered_ms` or `error`; `stored` is
/// false when there is no second.
pub fn test_second_sign_in(
    agent: &AgentConfig,
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
    redactor: &ouro_core::redact::SecretRedactor,
) -> Value {
    let lookup = CredentialLookup::default();
    let signed_in = match SignedIn::new(SECOND_COPILOT, creds, &lookup, ctx, |settings| settings) {
        Ok(signed_in) => signed_in,
        Err(DaemonError::CredentialRequired { .. }) => {
            return json!({"credential": SECOND_COPILOT, "stored": false, "asked": []});
        }
        Err(error) => {
            let why = redactor.redact(&error.to_string());
            let asked = json!([{"what": "the stored sign-in", "error": why}]);
            return json!({"credential": SECOND_COPILOT, "stored": true, "asked": asked});
        }
    };
    let mut models: Vec<(LaneName, String)> = Vec::new();
    for lane in [LaneName::Outward, LaneName::Inner] {
        let selected = agent.lane(lane);
        let first = selected.provider.clone().zip(selected.model.clone());
        let fallbacks = parse_lane_fallbacks(agent, lane);
        let chain = first
            .into_iter()
            .chain(fallbacks.into_iter().map(|t| (t.provider, t.model)));
        for (provider, model) in chain {
            if credentials::is_copilot(&provider) && !models.iter().any(|(_, m)| *m == model) {
                models.push((lane, model));
            }
        }
    }
    let mut refused = None;
    let mut told = |what: &str, answer: std::result::Result<u64, ModelError>| {
        let error = answer.as_ref().err();
        if let Some(turned_away) = error.filter(|e| is_sign_in_turned_away(e)) {
            refused = Some(turned_away.clone());
        }
        json!({
            "what": what,
            "answered_ms": answer.as_ref().ok(),
            "error": error.map(|e| redactor.redact(&e.to_string())),
        })
    };
    let mut asked = Vec::new();
    for (lane, model) in &models {
        let request = test_request(agent, *lane, model);
        let answer = signed_in.ask(|settings| {
            let executor = build_executor(settings.clone(), ctx);
            ask_once(executor.as_ref(), &request, ctx.clock.as_ref())
        });
        asked.push(told(model, answer));
    }
    let search = signed_in.ask(|settings| {
        let ProviderSettings::Copilot(config) = settings else {
            return Err(ModelError::Invalid("not a Copilot credential".into()));
        };
        let (transport, clock) = (Arc::clone(&ctx.transport), Arc::clone(&ctx.clock));
        let began = clock.now_ms();
        CopilotProvider::new(config.clone(), transport, clock).web_search("GitHub Copilot", 1)?;
        Ok(ctx.clock.now_ms().saturating_sub(began))
    });
    asked.push(told("web search", search));
    // One that answered after another was refused doesn't make the sign-in fine.
    if let Some(error) = refused {
        let _ = signed_in.ask(|_| Err::<(), _>(error.clone()));
    }
    json!({"credential": SECOND_COPILOT, "stored": true, "asked": asked})
}

/// The models a provider lists for this agent's own credential, with what the listing says of
/// each (window, effort) and what came from the static table instead.
#[derive(Debug, Clone)]
pub struct ProviderOffer {
    pub provider: String,
    pub url: String,
    pub models: Vec<ouro_providers::ModelInfo>,
}

/// Asks `provider`'s live `/models` with the agent's stored credential.
pub fn provider_offer(
    provider: &str,
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
    redactor: &ouro_core::redact::SecretRedactor,
) -> std::result::Result<ProviderOffer, String> {
    let signed_in = asked_with(provider, creds, ctx).map_err(|error| match error {
        DaemonError::CredentialRequired { .. } => format!("no `{provider}` credential is stored"),
        DaemonError::CredentialUnreadable { .. } => {
            format!("the stored `{provider}` credential could not be read")
        }
        error => redactor.redact(&error.to_string()),
    })?;
    signed_in
        .ask(|settings| {
            let catalog = model_catalog(settings.clone(), ctx)?;
            let (url, _) = catalog.offered()?;
            Ok(ProviderOffer {
                provider: provider.to_string(),
                url,
                models: catalog.list(),
            })
        })
        .map_err(|e| redactor.redact(&e.to_string()))
}

/// `provider`'s settings with each of the agent's stored sign-ins.
fn asked_with(
    provider: &str,
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
) -> Result<SignedIn<ProviderSettings>> {
    let lookup = CredentialLookup::default();
    Ok(SignedIn::new(provider, creds, &lookup, ctx, |settings| settings)?.listing())
}

/// What doctor's check of the agent's Copilot sign-ins found.
#[derive(Default)]
pub struct CheckedSignIns {
    /// How GitHub took each of the two, or `None` with fewer.
    pub both: Option<Vec<Value>>,
    /// The store couldn't be read, so there may be two.
    pub maybe_two: bool,
    /// When each personal access token among them ends, for an agent with one too.
    pub ends: Vec<Value>,
    /// The others, for which no date can be read.
    pub undated: Vec<Value>,
}

/// How long before a sign-in ends doctor says so and looks for a newer one. 7 days: the author of
/// #4127, 2026-12-25; guess.
pub const SIGN_IN_ENDS_SOON_MS: u64 = 7 * 24 * 60 * 60_000;

/// Takes the newer token the agent's vault holds for a Copilot sign-in that ends soon, once GitHub
/// has answered it. Without `take` it only says which it would take.
pub fn renew_sign_ins(
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
    take: bool,
) -> Vec<Value> {
    let Ok(signed_in) = asked_with("github-copilot", creds, ctx) else {
        return Vec::new();
    };
    let transport = ctx.transport.as_ref();
    let renewed = signed_in.renew(transport, SIGN_IN_ENDS_SOON_MS, take, |settings| {
        model_catalog(settings.clone(), ctx)?.offered()?;
        Ok(())
    });
    if take {
        tell_receipts(ctx, &renewed, ["sign_in_renewed", "sign_in_not_renewed"]);
    }
    renewed
}

/// Saves a Copilot sign-in that GitHub answers over the copy in the agent's vault that it refuses.
/// Without `save` it only says which it would.
pub fn mend_vault_copies(
    creds: &Arc<CredentialManager>,
    ctx: &BuildContext,
    save: bool,
) -> Vec<Value> {
    let Ok(signed_in) = asked_with("github-copilot", creds, ctx) else {
        return Vec::new();
    };
    let mended = signed_in.mend_vault_copies(save, |settings| {
        match model_catalog(settings.clone(), ctx)?.lists_models()? {
            true => Ok(()),
            false => Err(ModelError::Unavailable("GitHub listed no models".into())),
        }
    });
    if save {
        tell_receipts(
            ctx,
            &mended,
            ["vault_copy_replaced", "vault_copy_not_replaced"],
        );
    }
    mended
}

/// Emits `done` or `failed` for each receipt.
fn tell_receipts(ctx: &BuildContext, receipts: &[Value], [done, failed]: [&'static str; 2]) {
    for one in receipts {
        let (event, level) = if one["ok"] == json!(true) {
            (done, Level::Info)
        } else {
            (failed, Level::Warn)
        };
        ctx.sink.emit(
            TelemetryEvent::new("daemon", event, level, ctx.clock.now_ms())
                .attr("credential", one["credential"].as_str().unwrap_or_default())
                .attr("did", one["did"].as_str().unwrap_or_default()),
        );
    }
}

/// The providers other than Copilot that `agent`'s models use, as [`CheckedSignIns::undated`].
pub(crate) fn undated_keys(agent: &AgentConfig) -> Vec<Value> {
    let lanes = [LaneName::Outward, LaneName::Inner];
    let used = lanes.into_iter().flat_map(|lane| {
        let fallbacks = parse_lane_fallbacks(agent, lane)
            .into_iter()
            .map(|f| f.provider);
        agent
            .lane(lane)
            .provider
            .clone()
            .into_iter()
            .chain(fallbacks)
    });
    let used: BTreeSet<String> = used
        .filter(|name| name != SYNTHETIC_PROVIDER && !credentials::is_copilot(name))
        .collect();
    used.into_iter()
        .map(|name| json!({"credential": name, "none": false, "why": "the provider doesn't say"}))
        .collect()
}

/// Has GitHub list its models for each of the agent's two Copilot sign-ins, so that one it no
/// longer takes shows before a turn needs it ([`CredentialManager::sign_ins`]), and asks when each
/// ends.
pub fn check_sign_ins(creds: &Arc<CredentialManager>, ctx: &BuildContext) -> CheckedSignIns {
    let signed_in = match asked_with("github-copilot", creds, ctx) {
        Ok(signed_in) => signed_in,
        Err(error) => {
            return CheckedSignIns {
                maybe_two: !matches!(error, DaemonError::CredentialRequired { .. }),
                ..CheckedSignIns::default()
            };
        }
    };
    let both = signed_in.check_both(|settings| {
        model_catalog(settings.clone(), ctx)?.offered()?;
        Ok(())
    });
    CheckedSignIns {
        maybe_two: both.is_none() && signed_in.second_unread(),
        both,
        ends: signed_in.ends(ctx.transport.as_ref()),
        undated: signed_in.undated(),
    }
}

/// The one finding for a machine that could reach none of the models it asked.
pub const NONE_REACHED: &str = "lane_models_unreachable";

/// One finding per model of `agent`'s that didn't answer, naming each lane that uses it, or
/// [`NONE_REACHED`] alone when none could be reached at more than one provider: what they share is
/// this machine. `agent` is as `ouro --agent` takes it ([`ouro_core::ouro_cli::agent_word`]).
pub fn lane_probe_diagnostics(agent: &str, probes: &[LaneProbe]) -> Vec<Diagnostic> {
    let mut silent: Vec<(&LaneProbe, &Unanswered, Vec<String>)> = Vec::new();
    for p in probes {
        let Err(why) = &p.answered else { continue };
        let kind = if p.fallback {
            "fallback model"
        } else {
            "model"
        };
        let used = format!("the `{}` lane's {kind}", p.lane);
        match silent
            .iter_mut()
            .find(|(q, ..)| (&q.provider, &q.model) == (&p.provider, &p.model))
        {
            Some((.., lanes)) => lanes.push(used),
            None => silent.push((p, why, vec![used])),
        }
    }
    let unreached = |p: &LaneProbe| {
        p.answered
            .as_ref()
            .is_err_and(|e| e.cause == Silence::Unreachable)
    };
    let providers: BTreeSet<&str> = probes.iter().map(|p| p.provider.as_str()).collect();
    if providers.len() > 1 && probes.iter().all(unreached) {
        let models: Vec<String> = silent
            .iter()
            .map(|(p, ..)| format!("`{}/{}`", p.provider, p.model))
            .collect();
        let whys: BTreeSet<&str> = silent.iter().map(|(_, e, _)| e.why.as_str()).collect();
        return vec![Diagnostic::new(
            Severity::Error,
            NONE_REACHED,
            format!(
                "this machine couldn't reach any of the {} models it asked, at {} providers: {} ({})",
                models.len(),
                providers.len(),
                models.join(", "),
                whys.into_iter().collect::<Vec<_>>().join("; ")
            ),
            RepairActor::AgentRunnable,
            format!(
                "check this machine's network connection, then run `ouro models --agent {agent} --test`"
            ),
        )];
    }
    let finding = |(p, Unanswered { why, cause }, lanes): (
        &LaneProbe,
        &Unanswered,
        Vec<String>,
    )| {
        let provider = &p.provider;
        let which = format!("{} `{provider}/{}`", lanes.join(" and "), p.model);
        let (code, says, fix) = if *cause == Silence::Busy {
            (
                "lane_model_busy",
                format!(
                    "{which} turned a one-line request away for as long as a turn waits: {why}"
                ),
                format!(
                    "see what else is using the `{provider}` account and whether the provider reports an outage; a turn moves to the lane's next model meanwhile, if it has one"
                ),
            )
        } else {
            (
                "lane_model_unanswered",
                format!("{which} didn't answer a one-line request: {why}"),
                if *cause == Silence::NotBuilt {
                    format!("sign in: {}", sign_in(agent, provider))
                } else if *cause == Silence::Unreachable {
                    p.network_fix(agent)
                } else {
                    format!(
                        "`ouro models --agent {agent} --test --lane {}` tests it again and says whether to sign in, wait or pick another model",
                        p.lane
                    )
                },
            )
        };
        Diagnostic::new(Severity::Error, code, says, RepairActor::AgentRunnable, fix)
    };
    silent.into_iter().map(finding).collect()
}
