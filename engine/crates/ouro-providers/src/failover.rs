//! Opt-in, lane-guarded failover across providers. It never runs unless explicitly constructed from
//! configuration.

use crate::copilot::is_sign_in_turned_away;
use crate::retry::is_retryable;
use crate::wire::{prime_stream, retry_after_hint_ms};
use ouro_core::exec::{
    Alive, AnsweredBy, BackupOutage, CancelToken, Clock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StandIn,
};
use ouro_core::message::{ContentBlock, Message, Role};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use std::sync::{Arc, Mutex};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
pub struct FailoverEntry {
    pub lane: String,
    pub provider: String,
    pub model: String,
    pub executor: Arc<dyn ModelExecutor>,
}

impl FailoverEntry {
    pub fn new(lane: &str, provider: &str, model: &str, executor: Arc<dyn ModelExecutor>) -> Self {
        Self {
            lane: lane.into(),
            provider: provider.into(),
            model: model.into(),
            executor,
        }
    }

    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// `error`, saying whose sign-in it is when that was refused.
    fn failed_with(&self, mut error: ModelError) -> ModelError {
        if let ModelError::SignInRefused { provider, .. } = &mut error {
            provider.get_or_insert_with(|| self.provider.clone());
        }
        error
    }
}

/// Whether to ask the next entry. An account that may not use Copilot any more says so with a 403,
/// which isn't a refused sign-in to the caller.
fn next_may_answer(why: &ModelError) -> bool {
    why.fails_over() || is_sign_in_turned_away(why)
}

/// Of the failures in one chain, the one the caller should act on, the newest of equals. A turn
/// waits for a sign-in as long as it takes, asking the others meanwhile. Else the model that can be
/// tried again soonest decides whether waiting helps. That one comes first `partway` through an
/// answer too: nothing waits for a sign-in there, but a model that had begun can be asked again.
/// With none to try again, the lane's own model losing its sign-in is what someone has to mend.
fn decisive(out: &[(String, ModelError)], partway: bool) -> Option<ModelError> {
    let refused = |e: &ModelError| !partway && matches!(e, ModelError::SignInRefused { .. });
    let lost = |at: usize, e: &ModelError| at == 0 && !partway && is_sign_in_turned_away(e);
    let newest_first = out.iter().map(|(_, error)| error).enumerate().rev();
    newest_first
        .min_by_key(|(at, e)| {
            let hint = retry_after_hint_ms(e);
            (!refused(e), !is_retryable(e), !lost(*at, e), hint)
        })
        .map(|(_, error)| error.clone())
}

/// Adds what the turn wants its backup model told to the end of the message it answers.
fn tell_backup(req: &mut ModelRequest, entry: &FailoverEntry, out: &[(String, ModelError)]) {
    let inherited = req
        .fallback
        .as_ref()
        .and_then(|fallback| fallback.backup_outage.as_ref())
        .filter(|outage| outage.backup == entry.name());
    let out = inherited.map_or(out, |outage| outage.out.as_slice());
    if out.is_empty() {
        return;
    }
    let stand_in = StandIn {
        backup: &format!("{}/{}", entry.provider, req.asked_model()),
        out,
    };
    let teller = req.on_backup.as_ref();
    let Some(line) = teller.and_then(|t| t.0.standing_in(&stand_in)) else {
        return;
    };
    match req.messages.last_mut() {
        Some(last) if last.role == Role::User => last.content.push(ContentBlock::text(line)),
        _ => req.messages.push(Message::user_text(line)),
    }
}

/// Keep facts with the returned metadata, not on the chain or another concurrent request.
fn with_backup_outage(
    mut error: ModelError,
    entry: &FailoverEntry,
    out: &[(String, ModelError)],
) -> ModelError {
    if let ModelError::RefusedForNow { fallback, .. } = &mut error
        && !out.is_empty()
    {
        fallback.backup_outage = Some(Arc::new(BackupOutage {
            backup: entry.name(),
            out: out.to_vec(),
        }));
    }
    error
}

/// One recorded switch, kept so callers can tell the owner it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverTransition {
    pub lane: String,
    pub from_provider: String,
    pub from_model: String,
    /// `None` when the chain ran out of fallbacks.
    pub to_provider: Option<String>,
    pub to_model: Option<String>,
    pub reason: String,
    pub at_ms: u64,
    /// True when the switch happened after streaming had already begun.
    pub mid_stream: bool,
}

impl FailoverTransition {
    pub fn describe(&self) -> String {
        let phase = if self.mid_stream { " (mid-stream)" } else { "" };
        match (&self.to_provider, &self.to_model) {
            (Some(p), Some(m)) => format!(
                "{} lane: {}/{} failed{phase} ({}); switched to {p}/{m}",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
            _ => format!(
                "{} lane: {}/{} failed{phase} ({}); no fallback left",
                self.lane, self.from_provider, self.from_model, self.reason
            ),
        }
    }
}

struct FailoverState {
    lane: String,
    entries: Vec<FailoverEntry>,
    sink: Arc<dyn TelemetrySink>,
    clock: Arc<dyn Clock>,
    log: Mutex<Vec<FailoverTransition>>,
}

impl FailoverState {
    /// `asked_ms` is when `from` was asked, unless it failed midway through its answer. A refusal
    /// slower than the transport's read timeout came in pieces, or after another request such as
    /// the one for the provider's model list.
    fn record(
        &self,
        from: &FailoverEntry,
        to: Option<&FailoverEntry>,
        error: &ModelError,
        mid_stream: bool,
        asked_ms: Option<u64>,
    ) {
        let t = FailoverTransition {
            lane: self.lane.clone(),
            from_provider: from.provider.clone(),
            from_model: from.model.clone(),
            to_provider: to.map(|e| e.provider.clone()),
            to_model: to.map(|e| e.model.clone()),
            reason: error.to_string(),
            at_ms: self.clock.now_ms(),
            mid_stream,
        };
        let (name, level) = if to.is_some() {
            ("provider_failover", Level::Warn)
        } else {
            ("provider_failover_exhausted", Level::Error)
        };
        let mut event = TelemetryEvent::new("providers", name, level, t.at_ms);
        if let Some(asked_ms) = asked_ms {
            event = event.attr("took_ms", t.at_ms.saturating_sub(asked_ms));
        }
        self.sink.emit(
            event
                .attr("lane", t.lane.as_str())
                .attr("from_provider", t.from_provider.as_str())
                .attr("from_model", t.from_model.as_str())
                .attr("to_provider", t.to_provider.clone().unwrap_or_default())
                .attr("to_model", t.to_model.clone().unwrap_or_default())
                .attr("mid_stream", t.mid_stream)
                .attr("reason", t.reason.as_str()),
        );
        lock(&self.log).push(t);
    }
}

impl FailoverState {
    /// The next entry after `index` that `request` may go to.
    fn after(&self, index: usize, request: &ModelRequest) -> Option<&FailoverEntry> {
        let mut rest = self.entries.iter().skip(index + 1);
        rest.find(|entry| request.may_ask(&entry.model).is_ok())
    }
}

/// Ordered providers for ONE lane. Built only from explicit `providerFallback` configuration;
/// it fails over on outage-class errors, a refused sign-in and a model the provider does not offer
/// (before and during streaming), and never crosses lanes.
pub struct FailoverChain {
    state: Arc<FailoverState>,
}

impl FailoverChain {
    pub fn new(
        lane: &str,
        entries: Vec<FailoverEntry>,
        sink: Arc<dyn TelemetrySink>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelError> {
        if entries.is_empty() {
            return Err(ModelError::Invalid("failover chain has no entries".into()));
        }
        if let Some(bad) = entries.iter().find(|e| e.lane != lane) {
            return Err(ModelError::Invalid(format!(
                "failover entry {}/{} belongs to lane `{}`, not `{lane}`; lanes never fall back to each other",
                bad.provider, bad.model, bad.lane
            )));
        }
        Ok(Self {
            state: Arc::new(FailoverState {
                lane: lane.into(),
                entries,
                sink,
                clock,
                log: Mutex::new(Vec::new()),
            }),
        })
    }

    pub fn lane(&self) -> &str {
        &self.state.lane
    }

    pub fn transitions(&self) -> Vec<FailoverTransition> {
        lock(&self.state.log).clone()
    }

    /// Returns and clears the log (for reporting to the owner exactly once).
    pub fn take_transitions(&self) -> Vec<FailoverTransition> {
        std::mem::take(&mut *lock(&self.state.log))
    }
}

struct FailoverStream {
    state: Arc<FailoverState>,
    index: usize,
    current: ModelStream,
    original_request: ModelRequest,
    /// The entries that didn't answer this request, or stopped partway, each with why.
    out: Vec<(String, ModelError)>,
    cancel: CancelToken,
    emitted_text: String,
    /// Where in `emitted_text` the entry answering now began.
    wrote_from: usize,
    emitted_tool_use: bool,
    /// Used a tool other than `rest`, which only ends the turn.
    did_something: bool,
    done: bool,
}

/// Continue from what the reader saw, never from the interrupted call's arguments.
pub(crate) fn continuation_request(original: &ModelRequest, emitted_text: &str) -> ModelRequest {
    let mut req = original.clone();
    if !emitted_text.is_empty() {
        req.messages
            .push(Message::assistant(vec![ContentBlock::text(emitted_text)]));
        req.messages.push(Message::user_text(
            "Continue seamlessly from where the previous response was interrupted without repeating any text already emitted.",
        ));
    }
    req
}

impl FailoverStream {
    /// Tells the turn which model this step's answer came from. A blank one tells nothing: the turn
    /// asks again after it. What a backup wrote counts even if it broke off; the lane's own model is
    /// back only once it has `finished`.
    fn credit(&self, finished: bool) {
        // An older model answers for a blocked one, which says nothing of the lane's own.
        if self.original_request.fallback.is_some() {
            return;
        }
        let by_backup = !self.out.is_empty();
        let used_tool = if by_backup {
            self.did_something
        } else {
            self.emitted_tool_use
        };
        let wrote = !self.emitted_text[self.wrote_from..].trim().is_empty();
        if let Some(teller) = &self.original_request.on_backup
            && (finished || by_backup)
            && (wrote || used_tool)
        {
            let by = match (by_backup, wrote) {
                (false, _) => AnsweredBy::Main,
                (true, true) => AnsweredBy::BackupText,
                (true, false) => AnsweredBy::BackupTool,
            };
            (teller.0).answered(&self.state.entries[0].name(), by);
        }
    }

    fn switch_after_outage(&mut self, initial_err: ModelError) -> Result<(), ModelError> {
        // The next model can think as long before its first words as the first one did.
        let _open = self.cancel.alive_while(Alive::ModelOpen);
        let failed_entry = &self.state.entries[self.index];
        let initial_err = failed_entry.failed_with(initial_err);
        self.state.record(
            failed_entry,
            self.state.after(self.index, &self.original_request),
            &initial_err,
            true,
            None,
        );
        self.credit(false);
        self.out.push((failed_entry.name(), initial_err.clone()));
        for next_idx in (self.index + 1)..self.state.entries.len() {
            let entry = &self.state.entries[next_idx];
            let mut told = self.original_request.clone();
            told.model.clone_from(&entry.model);
            if told.may_ask(&entry.model).is_err() {
                continue;
            }
            tell_backup(&mut told, entry, &self.out);
            let req = continuation_request(&told, &self.emitted_text);
            self.cancel.asks_model(req.asked_model());
            let asked = Some(self.state.clock.now_ms());
            // How long the turn has stood still counts from here.
            self.cancel.beat();
            match entry
                .executor
                .complete(&req, &self.cancel)
                .and_then(prime_stream)
            {
                Ok(stream) => {
                    self.index = next_idx;
                    self.wrote_from = self.emitted_text.len();
                    self.current = stream;
                    return Ok(());
                }
                // Nobody waits for a cancelled request, so its end is no failure to tell of.
                Err(e) if self.cancel.is_cancelled() => return Err(e),
                Err(e) if next_may_answer(&e) => {
                    let e = entry.failed_with(e);
                    self.state
                        .record(entry, self.state.after(next_idx, &req), &e, true, asked);
                    self.out.push((entry.name(), e));
                }
                Err(other) => return Err(with_backup_outage(other, entry, &self.out)),
            }
        }
        Err(decisive(&self.out, true).unwrap_or(initial_err))
    }
}

impl Iterator for FailoverStream {
    type Item = Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.done {
                return None;
            }
            match self.current.next() {
                None => {
                    self.done = true;
                    return None;
                }
                Some(Ok(event)) => {
                    match &event {
                        ModelEvent::TextDelta(t) => self.emitted_text.push_str(t),
                        ModelEvent::Block(ContentBlock::ToolUse { name, .. }) => {
                            self.emitted_tool_use = true;
                            self.did_something |= name != "rest";
                        }
                        ModelEvent::Stop(_) => {
                            self.done = true;
                            self.credit(true);
                        }
                        _ => {}
                    }
                    return Some(Ok(event));
                }
                Some(Err(e))
                    if next_may_answer(&e)
                        && !self.cancel.is_cancelled()
                        && !self.emitted_tool_use
                        && self.index + 1 < self.state.entries.len() =>
                {
                    if let Err(final_err) = self.switch_after_outage(e) {
                        self.done = true;
                        return Some(Err(final_err));
                    }
                }
                Some(Err(e)) => {
                    self.done = true;
                    if !next_may_answer(&e) {
                        return Some(Err(with_backup_outage(
                            e,
                            &self.state.entries[self.index],
                            &self.out,
                        )));
                    }
                    let entry = &self.state.entries[self.index];
                    let e = entry.failed_with(e);
                    self.credit(false);
                    self.out.push((entry.name(), e.clone()));
                    return Some(Err(decisive(&self.out, true).unwrap_or(e)));
                }
            }
        }
    }
}

impl ModelExecutor for FailoverChain {
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        self.state
            .entries
            .first()?
            .executor
            .cached_token_expiry_ms()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if request.lane != self.state.lane {
            return Err(ModelError::Invalid(format!(
                "request lane `{}` does not match failover chain lane `{}`",
                request.lane, self.state.lane
            )));
        }
        let mut out: Vec<(String, ModelError)> = Vec::new();
        // Told only when nobody could be asked: it says nothing about the ones that were.
        let mut skipped: Option<ModelError> = None;
        for (i, entry) in self.state.entries.iter().enumerate() {
            let mut req = request.clone();
            req.model = entry.model.clone();
            if let Err(why) = req.may_ask(&entry.model) {
                skipped.get_or_insert(why);
                continue;
            }
            tell_backup(&mut req, entry, &out);
            cancel.asks_model(req.asked_model());
            let asked = Some(self.state.clock.now_ms());
            if i > 0 {
                // How long the turn has stood still counts from here.
                cancel.beat();
            }
            match entry.executor.complete(&req, cancel).and_then(prime_stream) {
                Ok(stream) => {
                    return Ok(Box::new(FailoverStream {
                        state: Arc::clone(&self.state),
                        index: i,
                        current: stream,
                        original_request: request.clone(),
                        out,
                        cancel: cancel.clone(),
                        emitted_text: String::new(),
                        wrote_from: 0,
                        emitted_tool_use: false,
                        did_something: false,
                        done: false,
                    }));
                }
                // Nobody waits for a cancelled request, so its end is no failure to tell of.
                Err(e) if cancel.is_cancelled() => return Err(e),
                Err(e) if next_may_answer(&e) => {
                    let e = entry.failed_with(e);
                    self.state
                        .record(entry, self.state.after(i, &req), &e, false, asked);
                    out.push((entry.name(), e));
                }
                Err(other) => return Err(with_backup_outage(other, entry, &out)),
            }
        }
        Err(decisive(&out, request.partway)
            .or(skipped)
            .unwrap_or_else(|| ModelError::Invalid("failover chain has no entries".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::ModelFallback;

    #[test]
    fn outage_facts_decorate_only_fabricated_fallback_metadata_without_observing_it() {
        struct NeverCalled;
        impl ModelExecutor for NeverCalled {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> Result<ModelStream, ModelError> {
                panic!("metadata decoration must not execute a request");
            }
        }
        let entry = FailoverEntry::new("outward", "secondary", "newer", Arc::new(NeverCalled));
        let error = ModelError::RefusedForNow {
            category: "synthetic".into(),
            fallback: ModelFallback {
                from: "newer".into(),
                to: "older".into(),
                answered: false,
                backup_outage: None,
            },
        };
        assert_eq!(with_backup_outage(error.clone(), &entry, &[]), error);
        let out = vec![(
            "primary/main".into(),
            ModelError::Unreachable("fabricated outage".into()),
        )];
        let decorated = with_backup_outage(error.clone(), &entry, &out);
        let ModelError::RefusedForNow { category, fallback } = decorated else {
            panic!("the existing decision must be preserved");
        };
        assert_eq!(category, "synthetic");
        assert_eq!(
            (&*fallback.from, &*fallback.to, fallback.answered),
            ("newer", "older", false)
        );
        assert_eq!(
            fallback.backup_outage,
            Some(Arc::new(BackupOutage {
                backup: "secondary/newer".into(),
                out: out.clone(),
            }))
        );
        assert_eq!(with_backup_outage(error.clone(), &entry, &[]), error);
        for error in [
            ModelError::Refused("synthetic".into()),
            ModelError::InvalidRequest("synthetic".into()),
            ModelError::Cancelled,
            out[0].1.clone(),
        ] {
            assert_eq!(with_backup_outage(error.clone(), &entry, &out), error);
        }
    }
}
