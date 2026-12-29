use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, Clock, SystemClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts, Said};
use ouro_sense_host::identity::{BoundSender, GroupChat};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{
    ApprovalDecision, FrictionNote, ReplyTo, TurnReply, TurnRequest, TurnRunner, Unplaced, Wrote,
};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a test waits for the host before failing. It returns as soon as the condition
/// holds, so it only bounds a broken run. It must outlast the host's own longest wait inside a
/// turn, a send waiting up to 15 s for the sense's receipt (`SEND_TIMEOUT`): on a slow runner
/// (Windows CI runs this suite ~20x slower than a laptop) a turn legitimately stays queued that
/// long, and a shorter bound fails a correct host (#2757).
pub const T: Duration = Duration::from_secs(30);

/// How long a parked turn waits to be let go. The test takes several steps meanwhile, each of
/// which may take up to `T` on a slow runner, so this outlasts them together. It only ends a
/// test that failed before letting its turn go.
pub const PARKED: Duration = Duration::from_secs(300);

#[derive(Default)]
pub struct Recorder {
    /// Runs once, while the next message is being delivered.
    pub during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub outbound: Mutex<Vec<OutboundParams>>,
    /// While set, nobody can say whether what is sent arrived.
    pub unconfirmed: AtomicBool,
    pub refusal: Mutex<Option<RpcError>>,
    /// Refuses what a paused sense holds, while it is set.
    pub holding: Mutex<bool>,
    pub next_refusal: Mutex<Option<RpcError>>,
    pub display: Mutex<Option<Display>>,
    pub receipt_id: Mutex<Option<String>>,
    pub typing: Mutex<Vec<TypingState>>,
    pub paused: Mutex<Vec<bool>>,
    pub executed: Mutex<Vec<String>>,
    /// What an action answers in place of its result, while it is set.
    pub action_error: Mutex<Option<RpcError>>,
    pub action_result: Mutex<Option<serde_json::Value>>,
    pub vouches: Mutex<VecDeque<Result<bool, RpcError>>>,
    pub cancelled: Mutex<Vec<String>>,
    /// What `sense.probe` answers; `None` keeps the SDK's "no round trip" default, and an
    /// error starting "unknown method" answers as a sense built before `sense.probe` would.
    pub probe: Mutex<Option<Result<String, String>>>,
    /// What `sense.repair` changed; `None` keeps the SDK's "nothing to repair" default, and
    /// `Some(None)` answers that nothing needed it.
    pub repair: Mutex<Option<Option<String>>>,
}

impl SenseHandler for Recorder {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        if *self.holding.lock().unwrap() && p.waits_for_resume() {
            return Err(RpcError::paused("sense is paused"));
        }
        self.outbound.lock().unwrap().push(p.clone());
        let error = self
            .next_refusal
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.refusal.lock().unwrap().clone());
        let refused = error.as_ref().is_some_and(|error| {
            error
                .data
                .as_ref()
                .and_then(|data| data["nothing_sent"].as_bool())
                == Some(true)
        });
        if !refused && let Some(display) = self.display.lock().unwrap().as_mut() {
            display.show(p);
        }
        if let Some(error) = error {
            return Err(error);
        }
        Ok(DeliveryReceipt {
            external_message_id: self
                .receipt_id
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "ext-1".into()),
            delivered_at: match self.unconfirmed.load(Ordering::SeqCst) {
                true => DELIVERY_UNCONFIRMED,
                false => 1,
            },
            other_message_ids: vec![],
        })
    }
    fn reaction(&self, p: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        Ok(DeliveryReceipt {
            external_message_id: p.target_external_id,
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
    fn typing(&self, p: TypingParams) {
        self.typing.lock().unwrap().push(p.state);
    }
    fn pause(&self, paused: bool) {
        self.paused.lock().unwrap().push(paused);
    }
    fn execute_action(&self, r: &ActionRequest) -> ActionResult {
        self.executed.lock().unwrap().push(r.request_id.clone());
        if r.action == ActionName::PersonVouch
            && let Some(result) = self.vouches.lock().unwrap().pop_front()
        {
            return match result {
                Ok(known) => ActionResult::ok(&r.request_id, serde_json::json!({"known": known})),
                Err(error) => ActionResult::error(&r.request_id, error),
            };
        }
        if let Some(error) = self.action_error.lock().unwrap().clone() {
            return ActionResult::error(&r.request_id, error);
        }
        let said = self.action_result.lock().unwrap().clone();
        ActionResult::ok(
            &r.request_id,
            said.unwrap_or_else(|| serde_json::json!({"done": true})),
        )
    }
    fn probe(&self) -> Result<String, RpcError> {
        match self.probe.lock().unwrap().clone() {
            Some(Ok(says)) => Ok(says),
            Some(Err(why)) if why.starts_with("unknown method") => {
                Err(RpcError::new(code::METHOD_NOT_FOUND, why))
            }
            Some(Err(why)) if why.starts_with("not serving") => {
                Err(RpcError::new(code::UNSUPPORTED, why))
            }
            Some(Err(why)) => Err(RpcError::new(code::RETRYABLE, why)),
            None => Err(RpcError::new(code::UNSUPPORTED, "no round trip to try")),
        }
    }
    fn repair(&self) -> Result<Option<String>, RpcError> {
        let changed = self.repair.lock().unwrap().clone();
        changed.ok_or_else(|| RpcError::new(code::UNSUPPORTED, "nothing to repair"))
    }
    fn cancel_action(&self, id: &str) {
        self.cancelled.lock().unwrap().push(id.into());
    }
}

#[derive(Default)]
pub struct Display {
    pub messages: Vec<OutboundParams>,
    streams: std::collections::HashMap<String, usize>,
}

impl Display {
    fn show(&mut self, p: OutboundParams) {
        match p.kind {
            OutboundKind::StreamStart | OutboundKind::StreamUpdate | OutboundKind::StreamFinal => {
                let final_frame = matches!(p.kind, OutboundKind::StreamFinal);
                let id = p.stream_id.clone().expect("a stream has an id");
                if let Some(index) = self.streams.get(&id) {
                    if !p.text.is_empty() {
                        self.messages[*index].text = p.text;
                    }
                } else if !p.text.is_empty() {
                    self.streams.insert(id.clone(), self.messages.len());
                    self.messages.push(p);
                }
                if final_frame {
                    self.streams.remove(&id);
                }
            }
            _ if !p.text.is_empty() || !p.attachments.is_empty() => self.messages.push(p),
            _ => {}
        }
    }
}

impl Recorder {
    pub fn texts(&self) -> Vec<String> {
        self.outbound
            .lock()
            .unwrap()
            .iter()
            .map(|o| o.text.clone())
            .collect()
    }
}

pub fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let end = Instant::now() + T;
    while Instant::now() < end {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

/// Parks each caller until the test lets it go, in arrival order, so a test can act while a
/// turn is provably in the middle of running.
#[derive(Default)]
pub struct Gate {
    /// Arrivals so far, and how many of them the test has let go.
    state: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl Gate {
    pub fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        let me = state.0;
        self.cv.notify_all();
        let (_state, wait) = self
            .cv
            .wait_timeout_while(state, PARKED, |s| s.1 < me)
            .unwrap();
        assert!(!wait.timed_out(), "arrival {me} was never let go");
    }

    pub fn wait_reached(&self, n: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.0 < n).unwrap();
        assert!(
            !wait.timed_out(),
            "fewer than {n} arrivals reached the gate"
        );
    }

    pub fn release(&self) {
        self.state.lock().unwrap().1 += 1;
        self.cv.notify_all();
    }
}

pub fn friend(id: &str, trust: Trust, transport: &str, ext: &str) -> FriendRecord {
    FriendRecord {
        admission_state: None,
        kind: Some("human".into()),
        id: id.into(),
        name: id.into(),
        trust_level: trust,
        external_ids: vec![ExternalId {
            provider: transport.into(),
            external_id: ext.into(),
            tenant_id: None,
        }],
    }
}

pub struct Rig {
    pub dir: tempfile::TempDir,
    pub host: Host,
    pub store: ArcStore,
    pub sink: Arc<MemorySink>,
}

/// Runs `work` while another connection holds the database's write lock, as a frozen daemon
/// does, and saves a pause beside the database at `at_ms` before letting go.
#[allow(dead_code)]
pub fn paused_mid_write(rig: &Rig, at_ms: u64, work: impl FnOnce() + Send) {
    let other = ArcStore::open_bundle(rig.dir.path()).unwrap();
    std::thread::scope(|s| {
        let writing = other.transaction(|_| {
            s.spawn(work);
            // Long enough for `work` to look at the pause and come to wait for its write.
            std::thread::sleep(std::time::Duration::from_millis(500));
            ouro_arc::save_pause_beside_db(rig.dir.path(), true, at_ms)
        });
        writing.unwrap();
    });
}

pub fn config(dir: &std::path::Path) -> HostConfig {
    let mut c = HostConfig::new("testagent", MediaPolicy::new(&dir.join("staging")));
    c.senses = vec![
        SenseBinding::new(
            "chat",
            "tok-chat",
            vec![
                TransportBinding {
                    transport: "chat-dm".into(),
                    trust_ceiling: Trust::Family,
                },
                TransportBinding {
                    transport: "chat-public".into(),
                    trust_ceiling: Trust::Acquaintance,
                },
            ],
            true,
        ),
        SenseBinding::new(
            "voice",
            "tok-voice",
            vec![TransportBinding {
                transport: "phone".into(),
                trust_ceiling: Trust::Friend,
            }],
            false,
        ),
    ];
    c
}

/// [`friend`] with an id on this machine's own account (`local`): at Family trust, the owner.
pub fn owner_friend(id: &str, trust: Trust, transport: &str, ext: &str) -> FriendRecord {
    let mut f = friend(id, trust, transport, ext);
    f.external_ids.push(ExternalId {
        provider: "local".into(),
        external_id: id.into(),
        tenant_id: None,
    });
    f
}

/// The rig's friends. alice is the owner: the one Family human with an id on this machine's
/// own account (`local`). erin is Family too, but not the owner.
pub fn friends() -> Vec<FriendRecord> {
    vec![
        owner_friend("alice", Trust::Family, "chat-dm", "alice-ext"),
        friend("alice", Trust::Family, "chat-public", "alice-ext"),
        friend("bob", Trust::Friend, "chat-dm", "bob-ext"),
        friend("carol", Trust::Family, "phone", "+15550100"),
        friend("dana", Trust::Family, "imessage", "dana-ext"),
        friend("butler", Trust::Family, "a2a", "did:key:butler"),
        friend("erin", Trust::Family, "chat-dm", "erin-ext"),
    ]
}

pub fn rig_with(runner: Arc<dyn TurnRunner>, tweak: impl FnOnce(&mut HostConfig)) -> Rig {
    rig_with_friends(runner, tweak, friends())
}

pub fn rig_with_friends(
    runner: Arc<dyn TurnRunner>,
    tweak: impl FnOnce(&mut HostConfig),
    friends: Vec<FriendRecord>,
) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    rig_in(dir, runner, tweak, friends, Arc::new(SystemClock))
}

/// [`rig_with`], on the test's own `clock`.
pub fn rig_on(
    clock: Arc<dyn Clock>,
    runner: Arc<dyn TurnRunner>,
    tweak: impl FnOnce(&mut HostConfig),
) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    rig_in(dir, runner, tweak, friends(), clock)
}

/// A new host on `rig`'s bundle, as after a restart: the store is opened again from disk.
pub fn reopen(rig: Rig, runner: Arc<dyn TurnRunner>) -> Rig {
    reopen_on(Arc::new(SystemClock), rig, runner)
}

/// [`reopen`], on the test's own `clock`.
pub fn reopen_on(clock: Arc<dyn Clock>, rig: Rig, runner: Arc<dyn TurnRunner>) -> Rig {
    let Rig { dir, host, .. } = rig;
    drop(host);
    rig_in(dir, runner, |_| {}, friends(), clock)
}

pub fn rig_in(
    dir: tempfile::TempDir,
    runner: Arc<dyn TurnRunner>,
    tweak: impl FnOnce(&mut HostConfig),
    friends: Vec<FriendRecord>,
    clock: Arc<dyn Clock>,
) -> Rig {
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let mut cfg = config(dir.path());
    tweak(&mut cfg);
    let friends = StaticFriends(friends);
    let sink = Arc::new(MemorySink::default());
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(friends),
        runner,
        clock,
        telemetry: sink.clone(),
    });
    Rig {
        dir,
        host,
        store,
        sink,
    }
}

pub fn connect(
    host: &Host,
    sense: &str,
    token: &str,
    caps: Capabilities,
) -> (SenseClient, Arc<Recorder>) {
    let handler = Arc::new(Recorder::default());
    (
        connect_to(host, sense, token, caps, handler.clone()),
        handler,
    )
}

pub fn connect_to(
    host: &Host,
    sense: &str,
    token: &str,
    caps: Capabilities,
    handler: Arc<dyn SenseHandler>,
) -> SenseClient {
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let mut cfg = ClientConfig::new(sense, token, caps);
    cfg.reconnect = ReconnectPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(40),
    };
    SenseClient::start(
        cfg,
        Arc::new(connector),
        handler,
        Arc::new(MemorySink::default()),
    )
}

pub fn inbound(transport: &str, conv: &str, sender: &str, key: &str, text: &str) -> InboundParams {
    InboundParams {
        idempotency_key: key.into(),
        transport: transport.into(),
        conversation_id: conv.into(),
        thread_id: None,
        sender_external_id: sender.into(),
        // Unknown, so nothing says how long ago.
        sent_at: 0,
        content_blocks: vec![ContentBlock::Text { text: text.into() }],
        attachments: vec![],
        transport_meta: serde_json::Value::Null,
    }
}

type RunFn = dyn Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync;
type ResumeFn = dyn Fn(&ApprovalDecision) -> TurnReply + Send + Sync;

/// A handed message the agent was woken about, what the person got instead, and whether it may
/// have arrived.
pub type LeftOut = (String, Vec<String>, bool);

/// Their address, saved name and record.
pub type UnplacedSender = (String, Option<String>, Option<String>);

/// What a second look at the message with this key reads.
pub type Look = fn(&str) -> Option<String>;
/// A handed message that went back to its writer unsent, the writer's trust, and what the writer
/// is shown of what was written since.
pub type MovedOn = (String, Trust, Vec<(String, String)>);

pub struct FnRunner {
    pub run: Box<RunFn>,
    pub resume: Box<ResumeFn>,
    /// Whether its retried turns go on from saved steps.
    pub goes_on: std::sync::atomic::AtomicBool,
    /// What the host recorded as friction.
    pub friction: Mutex<Vec<FrictionNote>>,
    pub left_out: Mutex<Vec<LeftOut>>,
    /// Who the host asked to have placed.
    pub unplaced: Mutex<Vec<UnplacedSender>>,
    /// The conversation and words of each answer the host said arrived.
    pub arrived: Mutex<Vec<(String, Said)>>,
    /// What the host said each of those had read.
    pub arrived_read: Mutex<Vec<Option<Vec<String>>>>,
    pub moved_on: Mutex<Vec<MovedOn>>,
    /// Whether the agent can't be woken now.
    pub cant_wake: std::sync::atomic::AtomicBool,
    /// Whether its turns wrote to the chat with `send_message`.
    pub wrote: std::sync::atomic::AtomicBool,
    /// The one turn that did, when it matters which.
    pub wrote_as: Mutex<Option<String>>,
    /// What it wrote.
    pub words: Mutex<Wrote>,
    /// The turns that answered with `send_message`.
    pub sent_by: Mutex<Vec<String>>,
    /// The messages each of those sent, by whether it is known to have arrived.
    pub sends_arrive: Mutex<Vec<bool>>,
    /// Whether its model's provider refuses the sign-in.
    pub refused: std::sync::atomic::AtomicBool,
    /// What its second look reads, given the message the look follows.
    pub look: Mutex<Option<Look>>,
    /// The session of each refused turn the host said was written down.
    pub settled: Mutex<Vec<String>>,
}

impl FnRunner {
    pub fn new(
        run: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            run: Box::new(run),
            resume: Box::new(|_| TurnReply::Silent),
            goes_on: false.into(),
            friction: Mutex::default(),
            left_out: Mutex::default(),
            unplaced: Mutex::default(),
            arrived: Mutex::default(),
            arrived_read: Mutex::default(),
            moved_on: Mutex::default(),
            cant_wake: false.into(),
            wrote: false.into(),
            wrote_as: Mutex::default(),
            words: Mutex::new(Wrote {
                by: String::new(),
                text: "Let me look.".into(),
                confirmed: true,
            }),
            sent_by: Mutex::default(),
            sends_arrive: Mutex::new(vec![true]),
            refused: false.into(),
            look: Mutex::default(),
            settled: Mutex::default(),
        })
    }
}

impl TurnRunner for FnRunner {
    fn second_look(&self, _: &str, _: &str, _: &BoundSender, after: &str) -> Option<String> {
        self.look.lock().unwrap().and_then(|look| look(after))
    }
    fn refusal_settled(&self, session: &str) {
        self.settled.lock().unwrap().push(session.into());
    }

    fn goes_on(&self, _: &str, _: &str) -> Result<bool, String> {
        Ok(self.goes_on.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn model_refused(&self) -> bool {
        self.refused.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn already_sent(
        &self,
        _: &str,
        key: &str,
        _: &ouro_sense_host::runner::ReplyTo,
    ) -> Result<bool, String> {
        let which = self.wrote_as.lock().unwrap();
        let this = which.as_ref().is_none_or(|which| which == key);
        Ok(this && self.wrote.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn wrote(&self, _: &str, message: &str, _: &ReplyTo) -> Vec<Wrote> {
        let which = self.wrote_as.lock().unwrap();
        let this = (which.as_deref()).is_none_or(|key| ouro_arc::answers(key) == message);
        let wrote = this && self.wrote.load(std::sync::atomic::Ordering::SeqCst);
        let words = self.words.lock().unwrap().clone();
        let sent_by = self.sent_by.lock().unwrap();
        let answers = (sent_by.iter()).filter(|key| ouro_arc::answers(key) == message);
        let arrive = self.sends_arrive.lock().unwrap();
        let answers = answers.flat_map(|by| {
            arrive.iter().map(|&confirmed| Wrote {
                by: by.clone(),
                text: "Yes, that works.".into(),
                confirmed,
            })
        });
        wrote.then_some(words).into_iter().chain(answers).collect()
    }
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        if !req.cancel.may_ask() {
            return TurnReply::Silent;
        }
        let reply = (self.run)(req, on_delta);
        if let (TurnReply::Sent, Some(key)) = (&reply, &req.inbound_key) {
            self.sent_by.lock().unwrap().push(key.clone());
        }
        reply
    }
    fn resume(&self, _s: &str, d: &ApprovalDecision, _c: &CancelToken) -> TurnReply {
        (self.resume)(d)
    }
    fn arrived(&self, to: &ReplyTo, _: Option<&GroupChat>, said: &Said, read: Option<&[String]>) {
        let told = (to.conversation_id.clone(), said.clone());
        self.arrived.lock().unwrap().push(told);
        let read = read.map(<[String]>::to_vec);
        self.arrived_read.lock().unwrap().push(read);
    }
    fn left_out(
        &self,
        _: &str,
        _: &str,
        handed: &ouro_sense_host::relay::Handed<'_>,
        _: Trust,
        got: &[String],
        unsure: bool,
    ) -> Result<(), String> {
        let told = (handed.text.to_string(), got.to_vec(), unsure);
        self.left_out.lock().unwrap().push(told);
        Ok(())
    }
    fn unplaced(&self, who: &Unplaced<'_>) -> Result<(), String> {
        let own = |s: Option<&str>| s.map(str::to_string);
        let who = (who.address.into(), own(who.saved), own(who.record));
        self.unplaced.lock().unwrap().push(who);
        Ok(())
    }
    fn moved_on(
        &self,
        _: &str,
        _: &str,
        handed: &ouro_sense_host::relay::Handed<'_>,
        trust: Trust,
        since: &[ouro_sense_host::runner::NewerMessage],
    ) -> Result<(), String> {
        if self.cant_wake.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("not now".into());
        }
        let since = since.iter().map(|w| (w.who.clone(), w.text.clone()));
        let back = (handed.text.to_string(), trust, since.collect());
        self.moved_on.lock().unwrap().push(back);
        Ok(())
    }
    fn report_friction(&self, note: &FrictionNote) -> bool {
        if self.cant_wake.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        self.friction.lock().unwrap().push(note.clone());
        true
    }
}

pub fn echo_runner() -> Arc<FnRunner> {
    FnRunner::new(|req, _| TurnReply::Text(format!("echo: {}", req.text)))
}

pub fn text_caps() -> Capabilities {
    Capabilities::default()
}
