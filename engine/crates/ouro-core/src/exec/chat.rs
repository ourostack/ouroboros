//! Only the reader and tool own blocking work. The turn keeps its session lock, mailbox and
//! history on the calling thread, so a late return cannot commit another step.

use super::{
    CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream, ToolCall,
    ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

// 3 min: Slugger, 2026-12-26 (#3801), initial estimate for an abandoned step. Count turn_stalled.
const ABANDONED_MS: u64 = 180_000;
// 100 ms: turn recovery worker, 2026-12-27 (#3801), estimated cancellation latency for an uncooperative call.
const CHECK: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
struct State {
    last_ms: u64,
    active: usize,
    deadlines: Vec<(u64, u64)>,
    stalled: Option<&'static str>,
}

pub(super) struct Watch {
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch").field("state", &self.state).finish()
    }
}

impl Watch {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn beat(&self) {
        let mut state = self.state();
        state.last_ms = self.clock.now_ms();
    }
}

/// A live operation, even when there is nothing to read from it. The idle interval begins
/// when the last such operation ends, not when it started.
#[must_use]
pub struct Activity {
    watch: Option<Arc<Watch>>,
    call: Option<u64>,
}

impl Drop for Activity {
    fn drop(&mut self) {
        if let Some(watch) = &self.watch {
            let mut state = watch.state();
            state.last_ms = watch.clock.now_ms();
            if let Some(call) = self.call {
                state.deadlines.retain(|(id, _)| *id != call);
            } else {
                state.active -= 1;
            }
        }
    }
}

impl CancelToken {
    /// Each attempt shares the conversation's mailbox, but owns its own stop and progress.
    pub fn chat_attempt(&self, clock: Arc<dyn Clock>) -> Self {
        let state = State {
            last_ms: clock.now_ms(),
            ..State::default()
        };
        self.child_with(Some(Arc::new(Watch {
            clock,
            state: Mutex::new(state),
        })))
    }

    pub(super) fn activity(&self, bounded: Option<(u64, Duration)>) -> Activity {
        if let Some(watch) = &self.0.chat {
            let mut state = watch.state();
            if let Some((call, limit)) = bounded {
                let ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
                state
                    .deadlines
                    .push((call, watch.clock.now_ms().saturating_add(ms)));
            } else {
                state.active += 1;
            }
        }
        Activity {
            watch: self.0.chat.clone(),
            call: bounded.map(|(id, _)| id),
        }
    }

    /// Hold while the provider still has an open request, including a quiet read between events.
    pub fn model_open(&self) -> Activity {
        self.activity(None)
    }

    pub fn stalled(&self) -> Option<&'static str> {
        self.0.chat.as_ref()?.state().stalled
    }

    fn receive<T>(&self, rx: &Receiver<T>, what: &'static str) -> Option<T> {
        loop {
            match rx.recv_timeout(CHECK) {
                Ok(value) => return Some(value),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let chat = self.0.chat.as_ref()?;
            let mut state = chat.state();
            if self.is_cancelled() {
                return None;
            }
            // The owner enforces its own deadline. A reader left hanging after the command
            // exited doesn't get to renew that deadline just by keeping its guard.
            let since = state
                .deadlines
                .iter()
                .fold(state.last_ms, |at, &(_, due)| at.max(due));
            if state.active == 0 && chat.clock.now_ms().saturating_sub(since) >= ABANDONED_MS {
                state.stalled = Some(what);
                self.cancel();
                return None;
            }
        }
    }

    /// Retry and failover can read the first event inside `complete`. Keep that read on the
    /// same worker as the rest of the stream, with no queue of buffered output.
    pub fn complete_model(
        &self,
        model: &Arc<dyn ModelExecutor>,
        request: &ModelRequest,
    ) -> Result<ModelStream, ModelError> {
        if self.0.chat.is_none() {
            return model.complete(request, self);
        }
        let (model, request) = (Arc::clone(model), request.clone());
        self.beat();
        let (tx, rx) = sync_channel(0);
        let token = self.clone();
        std::thread::Builder::new()
            .name("ouro-chat-reader".into())
            .spawn(move || {
                let read = crate::panics::catch(|| {
                    if token.is_cancelled() {
                        return Err(ModelError::Cancelled);
                    }
                    let stream = model.complete(&request, &token)?;
                    for mut event in stream {
                        if token.is_cancelled() && !matches!(event, Err(ModelError::Refused(_))) {
                            event = Err(ModelError::Cancelled);
                        }
                        let failed = event.is_err();
                        token.beat();
                        if tx.send(Some(event)).is_err() || failed {
                            break;
                        }
                    }
                    Ok(())
                });
                let end = read
                    .unwrap_or_else(|why| {
                        Err(ModelError::Invalid(format!("model reader stopped: {why}")))
                    })
                    .err()
                    .map(Err);
                let _ = tx.send(end);
            })
            .map_err(|e| ModelError::Unavailable(format!("could not start model reader: {e}")))?;
        let token = self.clone();
        // Sign-in failures have to reach the caller before it accepts the stream.
        let mut events = std::iter::from_fn(move || {
            token
                .receive(&rx, "model stream")
                .unwrap_or(Some(Err(ModelError::Cancelled)))
        })
        .fuse();
        let first = events.next().transpose()?;
        Ok(Box::new(first.into_iter().map(Ok).chain(events)))
    }

    /// Only the chat's detached worker may outlive its caller, never the caller's history writer.
    pub fn watch_tools(&self, tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
        if self.0.chat.is_some() {
            Arc::new(WatchedTools(tools))
        } else {
            tools
        }
    }
}

struct WatchedTools(Arc<dyn ToolExecutor>);

impl ToolExecutor for WatchedTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.0.descriptors()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.0.execute(call, ctx)
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        if cancel.0.chat.is_none() {
            return self.0.execute_cancellable(call, ctx, cancel);
        }
        let (tools, call, ctx, token) = (self.0.clone(), call.clone(), ctx.clone(), cancel.clone());
        let (tx, rx) = sync_channel(0);
        let worker = std::thread::Builder::new()
            .name("ouro-chat-tool".into())
            .spawn(move || {
                if token.is_cancelled() {
                    return;
                }
                let out = crate::panics::catch(|| tools.execute_cancellable(&call, &ctx, &token));
                let _ = tx.send(out);
            });
        if let Err(e) = worker {
            return ToolOutcome::error(format!("could not start tool: {e}"));
        }
        match cancel.receive(&rx, "tool call") {
            Some(Ok(out)) => out,
            Some(Err(why)) => std::panic::resume_unwind(Box::new(why)),
            None => ToolOutcome::error(
                "interrupted: this call may or may not have finished. Check what it did before repeating it.",
            ),
        }
    }
}
