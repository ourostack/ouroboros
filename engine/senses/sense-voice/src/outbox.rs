//! What callers said, on its way to the host. Each call has its own queue, sent in order off the
//! call's threads, so a dropped connection neither loses words nor holds up the call's audio.

use crate::handler::{ShutdownSignal, lock};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{ClientError, InboundParams, ReconnectPolicy, SenseClient, now_ms};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};

type TurnedDown = Box<dyn Fn(&str) + Send + Sync>;

pub(crate) struct Outbox {
    /// Words not yet sent, by call. A call is here exactly while a thread is sending for it.
    waiting: Mutex<HashMap<String, VecDeque<InboundParams>>>,
    /// Woken when a call has nothing left to send.
    settled: Condvar,
    /// Told the call whose words the host took but runs no turn for.
    turned_down: OnceLock<TurnedDown>,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
}

impl Outbox {
    pub(crate) fn new(telemetry: Arc<dyn TelemetrySink>, shutdown: Arc<ShutdownSignal>) -> Self {
        Self {
            waiting: Mutex::new(HashMap::new()),
            settled: Condvar::new(),
            turned_down: OnceLock::new(),
            telemetry,
            shutdown,
        }
    }

    pub(crate) fn when_turned_down(&self, tell: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.turned_down.set(Box::new(tell));
    }

    pub(crate) fn send(self: &Arc<Self>, client: &Arc<SenseClient>, params: InboundParams) {
        let call_id = params.conversation_id.clone();
        let mut waiting = lock(&self.waiting);
        if let Some(queue) = waiting.get_mut(&call_id) {
            queue.push_back(params);
            return;
        }
        waiting.insert(call_id.clone(), VecDeque::from([params]));
        let (outbox, client) = (Arc::clone(self), Arc::downgrade(client));
        std::thread::spawn(move || outbox.drain(&client, &call_id));
    }

    /// Waits until nothing is left to send. After a shutdown, that is once it is all logged.
    pub(crate) fn wait_settled(&self) {
        let _settled = self
            .settled
            .wait_while(lock(&self.waiting), |waiting| !waiting.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn drain(&self, client: &Weak<SenseClient>, call_id: &str) {
        loop {
            let next = {
                let mut waiting = lock(&self.waiting);
                let next = waiting.get_mut(call_id).and_then(VecDeque::pop_front);
                if next.is_none() {
                    waiting.remove(call_id);
                    self.settled.notify_all();
                }
                next
            };
            let Some(params) = next else {
                return;
            };
            match self.send_until_taken(client, &params) {
                Ok(true) => {}
                Ok(false) => {
                    if let Some(tell) = self.turned_down.get() {
                        tell(call_id);
                    }
                }
                Err(error) => self.log("inbound_refused", Level::Error, &params, &error),
            }
        }
    }

    /// Sends one message until the host takes it, turns it down for good, or the sense stops.
    /// The host ignores a key it has seen, so sending again is safe when an answer was lost.
    /// Returns whether the sender gets a turn.
    fn send_until_taken(
        &self,
        client: &Weak<SenseClient>,
        params: &InboundParams,
    ) -> Result<bool, ClientError> {
        let mut told = false;
        loop {
            let error = match client.upgrade().map(|c| c.send_inbound(params)) {
                Some(Ok(ack)) => return Ok(ack.accepted),
                Some(Err(error)) => error,
                None => return Err(ClientError::NotConnected),
            };
            let passing = match &error {
                ClientError::Rejected(e) => e.is_retryable(),
                ClientError::BadResponse(_) => false,
                ClientError::NotConnected
                | ClientError::Backpressure
                | ClientError::Disconnected
                | ClientError::Timeout => true,
            };
            if !passing {
                return Err(error);
            }
            if !told {
                self.log("inbound_waiting", Level::Warn, params, &error);
                told = true;
            }
            if self.shutdown.wait(ReconnectPolicy::default().base) {
                return Err(error);
            }
        }
    }

    fn log(&self, event: &'static str, level: Level, params: &InboundParams, error: &ClientError) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", event, level, now_ms())
                .attr("call_id", params.conversation_id.as_str())
                .attr("transport", params.transport.as_str())
                .attr("error", error.to_string()),
        );
    }
}
