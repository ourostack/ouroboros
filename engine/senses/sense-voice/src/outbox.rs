//! What callers said, on its way to the host. Each call has its own queue, sent in order off the
//! call's threads, so a dropped connection neither loses words nor holds up the call's audio.

use crate::handler::{ShutdownSignal, lock};
use crate::twilio::CANT_TALK_LINE;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ClientError, ContentBlock, InboundParams, ReconnectPolicy, SenseClient, now_ms,
};
use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long a call can wait for the host to take it before the caller is told the agent can't talk
/// and the line ends. The agent that fixed ourostack/ouroboros#5656 chose it on 31 December 2026.
/// It is a guess: a dropped connection is back well within it, and nobody listens to silence for
/// much longer.
const HOST_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Outbox {
    /// Words not yet sent, by call. A call is here exactly while a thread is sending for it.
    waiting: Mutex<HashMap<String, VecDeque<InboundParams>>>,
    /// The first message of each call the host hasn't taken, and when it was given to us.
    untaken: Mutex<HashMap<String, (Instant, InboundParams)>>,
    /// Where a call that was given up on waits, because an update that keeps the host away starts
    /// the sense again too.
    folder: OnceLock<PathBuf>,
    /// The last message kept there for each call. Once the host has answered for it, the file goes.
    kept: Mutex<HashMap<String, String>>,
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
        let call_id = params.conversation_id.clone();
        if opens_call(&params) {
            lock(&self.untaken).insert(call_id, (Instant::now(), params.clone()));
        }
        self.queue(client, params);
    }

    fn queue(self: &Arc<Self>, client: &Arc<SenseClient>, params: InboundParams) {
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

    /// Gives up on a call the host has left waiting too long, so its line can end. What comes back
    /// tells the agent so. It is a message of its own because the host may have had the first one
    /// and lost only the answer, and it ignores a key it has seen.
    pub(crate) fn give_up(&self, call_id: &str) -> Option<InboundParams> {
        let mut untaken = lock(&self.untaken);
        if untaken.get(call_id)?.0.elapsed() < HOST_WAIT {
            return None;
        }
        let (_, mut told) = untaken.remove(call_id)?;
        let first = told.clone();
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
        self.keep(&[&first], &told);
        Some(told)
    }

    /// The call is over. If the host hasn't taken it, nobody is waiting any more, so there is no
    /// hurry; it is kept, so the agent still learns that they rang.
    pub(crate) fn over(&self, call_id: &str) {
        let mut untaken = lock(&self.untaken);
        if let Some((_, first)) = untaken.remove(call_id) {
            self.keep(&[], &first);
        }
    }

    fn keep(&self, before: &[&InboundParams], last: &InboundParams) {
        let call_id = &last.conversation_id;
        let Some(file) = self.file(call_id) else {
            return;
        };
        lock(&self.kept).insert(call_id.clone(), last.idempotency_key.clone());
        if let Err(e) = save(&file, &[before, &[last]].concat()) {
            self.log("unreached_not_saved", Level::Error, last, &e.to_string());
        }
    }

    /// Sends what an earlier run of the sense couldn't, and keeps what this one can't in `folder`.
    pub(crate) fn resume(self: &Arc<Self>, client: &Arc<SenseClient>, folder: PathBuf) {
        let folder = self.folder.get_or_init(|| folder);
        let mut kept = vec![];
        let saved = std::fs::read_dir(folder).into_iter().flatten().flatten();
        for file in saved {
            let messages = std::fs::read(file.path()).ok();
            let messages: Option<Vec<InboundParams>> =
                messages.and_then(|m| serde_json::from_slice(&m).ok());
            for message in messages.into_iter().flatten() {
                let (call, key) = (&message.conversation_id, &message.idempotency_key);
                lock(&self.kept).insert(call.clone(), key.clone());
                kept.push(message);
            }
        }
        // Nothing is sent until every key is known, or an early answer would leave its file here.
        for message in kept {
            self.queue(client, message);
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
        if kept.get(&params.conversation_id) == Some(&params.idempotency_key)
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
            if let Err(error) = self.send_until_taken(client, &params) {
                self.log("inbound_refused", Level::Error, &params, &error.to_string());
            }
        }
    }

    /// Sends one message until the host takes it, turns it down for good, or the sense stops.
    /// The host ignores a key it has seen, so sending again is safe when an answer was lost.
    fn send_until_taken(
        &self,
        client: &Weak<SenseClient>,
        params: &InboundParams,
    ) -> Result<(), ClientError> {
        let mut told = false;
        loop {
            let error = match client.upgrade().map(|c| c.send_inbound(params)) {
                Some(Ok(_)) => {
                    if opens_call(params) {
                        lock(&self.untaken).remove(&params.conversation_id);
                    }
                    self.settle(params);
                    return Ok(());
                }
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

/// Only the person who runs the agent can read it: it has a caller's number in it.
fn save(file: &Path, messages: &[&InboundParams]) -> std::io::Result<()> {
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
