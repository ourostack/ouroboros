//! What callers said, on its way to the host. Each call has its own queue, sent in order off the
//! call's threads, so a dropped connection neither loses words nor holds up the call's audio.

use crate::handler::{ShutdownSignal, lock};
use crate::twilio::CANT_TALK_LINE;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ClientError, ContentBlock, InboundAck, InboundParams, ReconnectPolicy, SenseClient, now_ms,
};
use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long a call can wait for the host to take it before the caller is told the agent can't talk
/// and the line ends. The agent that fixed ourostack/ouroboros#5656 chose it on 31 December 2026.
/// It is a guess: a dropped connection is back well within it, and nobody listens to silence for
/// much longer.
const HOST_WAIT: Duration = Duration::from_secs(5);

/// A message, and who waits to hear whether the host accepts it.
type Waiting = (InboundParams, Option<Sender<bool>>);

pub(crate) struct Outbox {
    /// Words not yet sent, by call. A call is here exactly while a thread is sending for it.
    waiting: Mutex<HashMap<String, VecDeque<Waiting>>>,
    /// The first message of each call the host hasn't taken, and when it was given to us.
    untaken: Mutex<HashMap<String, (Instant, InboundParams)>>,
    /// Where a call that was given up on waits, because an update that keeps the host away starts
    /// the sense again too.
    folder: OnceLock<PathBuf>,
    /// What is kept there for each call. Once the host has answered for the last, the file goes.
    kept: Mutex<HashMap<String, Vec<InboundParams>>>,
    /// Woken when a call has nothing left to send.
    settled: Condvar,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
}

impl Outbox {
    pub(crate) fn new(telemetry: Arc<dyn TelemetrySink>, shutdown: Arc<ShutdownSignal>) -> Self {
        Self {
            waiting: Mutex::new(HashMap::new()),
            untaken: Mutex::new(HashMap::new()),
            folder: OnceLock::new(),
            kept: Mutex::new(HashMap::new()),
            settled: Condvar::new(),
            telemetry,
            shutdown,
        }
    }

    pub(crate) fn send(self: &Arc<Self>, client: &Arc<SenseClient>, params: InboundParams) {
        self.take(client, params, None);
    }

    /// As [`Self::send`]. Brings what the host's acknowledgement says of whoever wrote it, once it
    /// comes: whether they may talk to the agent. Closes without a word if the host never takes it.
    pub(crate) fn send_and_hear(
        self: &Arc<Self>,
        client: &Arc<SenseClient>,
        params: InboundParams,
    ) -> Receiver<bool> {
        let (accepts, accepted) = channel();
        self.take(client, params, Some(accepts));
        accepted
    }

    fn take(
        self: &Arc<Self>,
        client: &Arc<SenseClient>,
        params: InboundParams,
        accepts: Option<Sender<bool>>,
    ) {
        let call_id = &params.conversation_id;
        if opens_call(&params) {
            lock(&self.untaken).insert(call_id.clone(), (Instant::now(), params.clone()));
        }
        // What follows a kept message is no use without it, nor it without what follows.
        if lock(&self.kept).contains_key(call_id) {
            self.keep(&[&params]);
        }
        self.queue(client, (params, accepts));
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

    /// Gives up on a call the host has left waiting too long, so its line can end, and says whether
    /// it did. The agent is told so in a message of its own, because the host may have had the first
    /// one and lost only the answer, and it ignores a key it has seen.
    pub(crate) fn give_up(self: &Arc<Self>, client: &Arc<SenseClient>, call_id: &str) -> bool {
        let first = {
            let mut untaken = lock(&self.untaken);
            match untaken.get(call_id) {
                Some((since, _)) if since.elapsed() >= HOST_WAIT => untaken.remove(call_id),
                _ => None,
            }
        };
        let Some((_, first)) = first else {
            return false;
        };
        let mut told = first.clone();
        told.idempotency_key = format!("voice:unreached:{call_id}");
        told.sent_at = now_ms();
        if let Some(meta) = told.transport_meta.as_object_mut() {
            meta.remove("direction");
        }
        told.content_blocks = vec![ContentBlock::Text {
            text: format!(
                "[You couldn't be reached when this call connected, so they were told \
                 \"{CANT_TALK_LINE}\" and the line ended. Nobody hears a reply on it.]"
            ),
        }];
        self.keep(&[&first, &told]);
        self.queue(client, (told, None));
        true
    }

    /// The call is over. If the host hasn't taken it, nobody is waiting any more, so there is no
    /// hurry; it is kept, so the agent still learns that they rang.
    pub(crate) fn over(&self, call_id: &str) {
        let mut untaken = lock(&self.untaken);
        if let Some((_, first)) = untaken.remove(call_id) {
            self.keep(&[&first]);
        }
    }

    /// Keeps these messages of one call after what is kept of it already.
    fn keep(&self, more: &[&InboundParams]) {
        let Some(last) = more.last() else {
            return;
        };
        let Some(file) = self.file(&last.conversation_id) else {
            return;
        };
        let mut kept = lock(&self.kept);
        let messages = kept.entry(last.conversation_id.clone()).or_default();
        messages.extend(more.iter().copied().cloned());
        if let Err(e) = save(&file, messages) {
            self.log("unreached_not_saved", Level::Error, last, &e.to_string());
        }
    }

    /// Sends what an earlier run of the sense couldn't, and keeps what this one can't in `folder`.
    pub(crate) fn resume(self: &Arc<Self>, client: &Arc<SenseClient>, folder: PathBuf) {
        let folder = self.folder.get_or_init(|| folder);
        let mut again = vec![];
        let saved = std::fs::read_dir(folder).into_iter().flatten().flatten();
        for file in saved {
            let messages = std::fs::read(file.path()).ok();
            let messages: Option<Vec<InboundParams>> =
                messages.and_then(|m| serde_json::from_slice(&m).ok());
            let messages = messages.unwrap_or_default();
            if let Some(last) = messages.last() {
                lock(&self.kept).insert(last.conversation_id.clone(), messages.clone());
            }
            again.extend(messages);
        }
        // Nothing is sent until all is known, or an early answer would leave its file here.
        for message in again {
            self.queue(client, (message, None));
        }
    }

    fn file(&self, call_id: &str) -> Option<PathBuf> {
        let mut name: String = call_id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        name.push_str(".json");
        Some(self.folder.get()?.join(name))
    }

    /// The host has answered for this message. If it is the last one kept for its call, the file
    /// goes.
    fn settle(&self, params: &InboundParams) {
        let mut kept = lock(&self.kept);
        let last = kept.get(&params.conversation_id).and_then(|m| m.last());
        if last.is_some_and(|last| last.idempotency_key == params.idempotency_key)
            && let Some(file) = self.file(&params.conversation_id)
        {
            kept.remove(&params.conversation_id);
            let _ = std::fs::remove_file(file);
        }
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
                Err(error) => {
                    // Whoever hears of it tells the host again, and that has a time of its own.
                    if accepts.is_some() && !is_passing(&error) {
                        lock(&self.untaken).remove(call_id);
                    }
                    self.log("inbound_refused", Level::Error, &params, &error.to_string());
                }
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
                Some(Ok(ack)) => {
                    if opens_call(params) {
                        lock(&self.untaken).remove(&params.conversation_id);
                    }
                    self.settle(params);
                    return Ok(ack);
                }
                Some(Err(error)) => error,
                None => return Err(ClientError::NotConnected),
            };
            if !is_passing(&error) {
                self.settle(params);
                return Err(error);
            }
            if !told {
                self.log("inbound_waiting", Level::Warn, params, &error.to_string());
                told = true;
            }
            // The caller hears nothing until the host is back.
            if lock(&self.untaken).contains_key(&params.conversation_id)
                && let Some(client) = client.upgrade()
            {
                client.connect_now();
            }
            if self.shutdown.wait(ReconnectPolicy::default().base) {
                return Err(error);
            }
        }
    }

    fn log(&self, event: &'static str, level: Level, params: &InboundParams, error: &str) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", event, level, now_ms())
                .attr("call_id", params.conversation_id.as_str())
                .attr("transport", params.transport.as_str())
                .attr("error", error),
        );
    }
}

/// Whether the host may still take the message: it was away or busy, and didn't turn it down.
fn is_passing(error: &ClientError) -> bool {
    match error {
        ClientError::Rejected(e) => e.is_retryable(),
        ClientError::BadResponse(_) => false,
        ClientError::NotConnected
        | ClientError::Backpressure
        | ClientError::Disconnected
        | ClientError::Timeout => true,
    }
}

/// Only the person who runs the agent can read it: it has a caller's number in it.
fn save(file: &Path, messages: &[InboundParams]) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(file)?
        .write_all(&serde_json::to_vec(messages)?)
}

/// Whether this is a call's first message, the only one that says which way the call went.
fn opens_call(params: &InboundParams) -> bool {
    params.transport_meta.get("direction").is_some()
}
