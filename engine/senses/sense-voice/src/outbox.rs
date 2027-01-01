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
    /// Where messages wait until the host has answered for them, in a file for each call, because an
    /// update that keeps the host away starts the sense again too.
    folder: OnceLock<PathBuf>,
    /// What is kept there, by call, oldest first.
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
        self.keep(&params);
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
        let mut told = first;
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
        self.keep(&told);
        self.queue(client, (told, None));
        true
    }

    /// The call is over. If the host hasn't taken it, nobody is waiting any more, so there is no
    /// hurry.
    pub(crate) fn over(&self, call_id: &str) {
        lock(&self.untaken).remove(call_id);
    }

    /// Keeps a message until the host has answered for it.
    fn keep(&self, params: &InboundParams) {
        let mut kept = lock(&self.kept);
        let messages = kept.entry(params.conversation_id.clone()).or_default();
        messages.push(params.clone());
        self.save(params, messages);
    }

    /// The host has answered for this message.
    fn settle(&self, params: &InboundParams) {
        let mut kept = lock(&self.kept);
        let Some(messages) = kept.get_mut(&params.conversation_id) else {
            return;
        };
        messages.retain(|m| m.idempotency_key != params.idempotency_key);
        self.save(params, messages);
        if messages.is_empty() {
            kept.remove(&params.conversation_id);
        }
    }

    /// Brings the file of the call that `params` is part of up to date.
    fn save(&self, params: &InboundParams, messages: &[InboundParams]) {
        let Some(file) = self.file(&params.conversation_id) else {
            return;
        };
        let saved = match messages {
            [] => std::fs::remove_file(file),
            _ => replace(&file, messages),
        };
        if let Err(e) = saved {
            self.log("unreached_not_saved", Level::Error, params, &e.to_string());
        }
    }

    /// Keeps messages in `folder` from now on, and brings what an earlier run of the sense left
    /// there, for [`Self::resume`].
    pub(crate) fn keep_in(&self, folder: PathBuf) -> Vec<InboundParams> {
        let folder = self.folder.get_or_init(|| folder);
        let mut left = vec![];
        for file in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let file = file.path();
            if file.extension().is_none_or(|kind| kind != "json") {
                // Half of a file that was being written when the sense was killed.
                let _ = std::fs::remove_file(file);
                continue;
            }
            let messages = std::fs::read(&file)
                .and_then(|m| Ok(serde_json::from_slice::<Vec<InboundParams>>(&m)?));
            match messages {
                Ok(messages) => {
                    if let Some(first) = messages.first() {
                        lock(&self.kept).insert(first.conversation_id.clone(), messages.clone());
                    }
                    left.extend(messages);
                }
                Err(error) => self.telemetry.emit(
                    TelemetryEvent::new(
                        "sense_voice",
                        "unreached_not_read",
                        Level::Error,
                        now_ms(),
                    )
                    .attr("file", file.display().to_string())
                    .attr("error", error.to_string()),
                ),
            }
        }
        left
    }

    /// Sends what an earlier run of the sense couldn't.
    pub(crate) fn resume(self: &Arc<Self>, client: &Arc<SenseClient>, left: Vec<InboundParams>) {
        for message in left {
            self.queue(client, (message, None));
        }
    }

    /// Whether the sense stopped before the host had an earlier message of this call. The next start
    /// sends them in order.
    fn comes_too_early(&self, params: &InboundParams) -> bool {
        self.shutdown.wait(Duration::ZERO)
            && lock(&self.kept)
                .get(&params.conversation_id)
                .and_then(|messages| messages.first())
                .is_some_and(|first| first.idempotency_key != params.idempotency_key)
    }

    fn file(&self, call_id: &str) -> Option<PathBuf> {
        let mut name: String = call_id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        name.push_str(".json");
        Some(self.folder.get()?.join(name))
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
            if self.comes_too_early(&params) {
                let why = "an earlier message of this call waits too";
                self.log("inbound_left", Level::Warn, &params, why);
                continue;
            }
            match self.send_until_taken(client, &params) {
                Ok(ack) => {
                    let _ = accepts.map(|accepts| accepts.send(ack.accepted));
                }
                Err(error) => {
                    // Whoever hears of it tells the host again, and that has a time of its own.
                    if accepts.is_some() && !is_passing(&error) {
                        lock(&self.untaken).remove(call_id);
                    }
                    let (event, level) = match is_passing(&error) {
                        true => ("inbound_left", Level::Warn),
                        false => ("inbound_refused", Level::Error),
                    };
                    self.log(event, level, &params, &error.to_string());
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

/// Puts `messages` in `file` in one step, so a kill leaves the old ones or the new. Only the person
/// who runs the agent can read it: it has a caller's number in it. Not synced, because a call's
/// threads wait for this and a sync can take long enough to hear; a power cut can lose the newest.
fn replace(file: &Path, messages: &[InboundParams]) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let new = file.with_extension("new");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(&new)?
        .write_all(&serde_json::to_vec(messages)?)?;
    std::fs::rename(new, file)
}

/// Whether this is a call's first message, the only one that says which way the call went.
fn opens_call(params: &InboundParams) -> bool {
    params.transport_meta.get("direction").is_some()
}
