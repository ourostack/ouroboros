//! What callers said, on its way to the host. Each call has its own queue, sent in order off the
//! call's threads, so a dropped connection neither loses words nor holds up the call's audio.

use crate::handler::{ShutdownSignal, lock};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ClientError, InboundAck, InboundParams, ReconnectPolicy, SenseClient, now_ms,
};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::Duration;

/// A message, and who waits to hear whether the host accepts it.
type Waiting = (InboundParams, Option<Sender<bool>>);

pub(crate) struct Outbox {
    /// Words not yet sent, by call. A call is here exactly while a thread is sending for it.
    waiting: Mutex<HashMap<String, VecDeque<Waiting>>>,
    /// Woken when a call has nothing left to send.
    settled: Condvar,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
}

impl Outbox {
    pub(crate) fn new(telemetry: Arc<dyn TelemetrySink>, shutdown: Arc<ShutdownSignal>) -> Self {
        Self {
            waiting: Mutex::new(HashMap::new()),
            settled: Condvar::new(),
            telemetry,
            shutdown,
        }
    }

    pub(crate) fn send(self: &Arc<Self>, client: &Arc<SenseClient>, params: InboundParams) {
        self.queue(client, (params, None));
    }

    /// As [`Self::send`]. Brings what the host's acknowledgement says of whoever wrote it, once it
    /// comes: whether they may talk to the agent. Closes without a word if the host never takes it.
    pub(crate) fn send_and_hear(
        self: &Arc<Self>,
        client: &Arc<SenseClient>,
        params: InboundParams,
    ) -> Receiver<bool> {
        let (accepts, accepted) = channel();
        self.queue(client, (params, Some(accepts)));
        accepted
    }

    fn queue(self: &Arc<Self>, client: &Arc<SenseClient>, message: Waiting) {
        let call_id = message.0.conversation_id.clone();
        let mut waiting = lock(&self.waiting);
        if let Some(queue) = waiting.get_mut(&call_id) {
            queue.push_back(message);
            return;
        }
        waiting.insert(call_id.clone(), VecDeque::from([message]));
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

    /// As [`Self::wait_settled`], for `at_most` this long.
    pub(crate) fn wait_settled_for(&self, at_most: Duration) {
        let _ = self
            .settled
            .wait_timeout_while(lock(&self.waiting), at_most, |waiting| !waiting.is_empty());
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
            let Some((params, accepts)) = next else {
                return;
            };
            match self.send_until_taken(client, &params) {
                Ok(ack) => {
                    let _ = accepts.map(|accepts| accepts.send(ack.accepted));
                }
                Err(error) => self.log("inbound_refused", Level::Error, &params, &error),
            }
        }
    }

    /// Sends one message until the host takes it, turns it down for good, or the sense stops.
    /// The host ignores a key it has seen, so sending again is safe when an answer was lost.
    fn send_until_taken(
        &self,
        client: &Weak<SenseClient>,
        params: &InboundParams,
    ) -> Result<InboundAck, ClientError> {
        let mut told = false;
        loop {
            let error = match client.upgrade().map(|c| c.send_inbound(params)) {
                Some(Ok(ack)) => return Ok(ack),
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
