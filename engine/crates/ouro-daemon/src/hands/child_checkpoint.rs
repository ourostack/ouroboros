//! A child's original contract and last durable step, kept with its one registry record.

use ouro_core::turn::TurnConfig;
use ouro_core::{
    CancelToken, Effort, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    SubagentSpec, SystemBlock, ThinkingConfig, Trust, Usage,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Progress {
    pub steps: u32,
    pub usage: Usage,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    pub spec: SubagentSpec,
    pub config: Config,
    pub history: Vec<Message>,
    pub progress: Progress,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Config {
    pub bundle_id: String,
    pub session_id: String,
    pub lane: String,
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
    pub effort: Option<Effort>,
    pub trust: Trust,
    pub depth: u32,
    pub deadline_ms: Option<u64>,
}

impl Checkpoint {
    pub fn new(spec: SubagentSpec, cfg: &TurnConfig) -> Self {
        Self {
            history: spec.context_slice.clone(),
            spec,
            config: Config {
                bundle_id: cfg.bundle_id.clone(),
                session_id: cfg.session_id.clone(),
                lane: cfg.lane.clone(),
                model: cfg.model.clone(),
                system: cfg.system.clone(),
                max_tokens: cfg.max_tokens,
                thinking: cfg.thinking.clone(),
                effort: cfg.effort,
                trust: cfg.trust,
                depth: cfg.subagent_depth,
                deadline_ms: cfg.deadline_ms,
            },
            progress: Progress::default(),
        }
    }

    pub fn restore(&self, base: &TurnConfig) -> Result<TurnConfig, String> {
        let saved = &self.config;
        if saved.bundle_id != base.bundle_id || saved.lane != base.lane || saved.model != base.model
        {
            return Err(
                "the child's saved bundle, lane or model no longer matches its runtime".into(),
            );
        }
        let mut cfg = base.clone();
        cfg.session_id = saved.session_id.clone();
        cfg.system = saved.system.clone();
        cfg.max_tokens = saved.max_tokens;
        cfg.thinking = saved.thinking.clone();
        cfg.effort = saved.effort;
        cfg.trust = saved.trust.min(base.trust);
        cfg.subagent_depth = saved.depth;
        cfg.deadline_ms = saved.deadline_ms;
        cfg.step_budget = self
            .spec
            .max_steps
            .map(|n| n.saturating_sub(self.progress.steps));
        cfg.token_budget = self.spec.max_tokens.map(|n| {
            n.saturating_sub(
                self.progress
                    .usage
                    .input_tokens
                    .saturating_add(self.progress.usage.output_tokens),
            )
        });
        cfg.expects_result = true;
        cfg.waiting = None;
        cfg.chat = None;
        cfg.cause = None;
        Ok(cfg)
    }
}

/// Counts only this child's work, not the context its parent handed it.
pub(super) struct CountingModel<'a> {
    pub inner: &'a dyn ModelExecutor,
    pub progress: Arc<Mutex<Progress>>,
}

impl ModelExecutor for CountingModel<'_> {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let stream = self.inner.complete(request, cancel)?;
        let progress = Arc::clone(&self.progress);
        Ok(Box::new(stream.inspect(move |event| {
            let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
            match event {
                Ok(ModelEvent::Usage(usage)) => progress.usage.add(usage),
                Ok(ModelEvent::Stop(_)) => progress.steps = progress.steps.saturating_add(1),
                _ => {}
            }
        })))
    }
}
