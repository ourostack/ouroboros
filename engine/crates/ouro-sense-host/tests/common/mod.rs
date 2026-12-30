use ouro_arc::ArcStore;
use ouro_core::exec::{CancelToken, Clock, SystemClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts, Said};
use ouro_sense_host::identity::GroupChat;
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{
    ApprovalDecision, FrictionNote, Hold, ReplyTo, Running, RunningJob, TurnReply, TurnRequest,
    TurnRunner, Wait,
};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::*;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a test waits for the host before failing. It returns as soon as the condition
/// holds, so it only bounds a broken run. It must outlast the host's own longest wait inside a
/// turn, a send waiting up to 15 s for the sense's receipt (`SEND_TIMEOUT`): on a slow runner
/// (Windows CI runs this suite ~20x slower than a laptop) a turn legitimately stays queued that
/// long, and a shorter bound fails a correct host (#2757).
pub const T: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Recorder {
    /// Runs once, while the next message is being delivered.
    pub during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub outbound: Mutex<Vec<OutboundParams>>,
    pub refusal: Mutex<Option<RpcError>>,
    pub typing: Mutex<Vec<TypingState>>,
    pub paused: Mutex<Vec<bool>>,
    pub executed: Mutex<Vec<String>>,
    /// What an action answers in place of its result, while it is set.
    pub action_error: Mutex<Option<RpcError>>,
    pub action_result: Mutex<Option<serde_json::Value>>,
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
        self.outbound.lock().unwrap().push(p);
        if let Some(error) = self.refusal.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(DeliveryReceipt {
            external_message_id: "ext-1".into(),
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
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.1 < me).unwrap();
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

fn rig_in(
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
    let client = SenseClient::start(
        cfg,
        Arc::new(connector),
        handler.clone(),
        Arc::new(MemorySink::default()),
    );
    (client, handler)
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
type JudgeFn = dyn Fn(&Running) -> Wait + Send + Sync;
type ResumeFn = dyn Fn(&ApprovalDecision) -> TurnReply + Send + Sync;

/// A handed message the agent was woken about, what the person got instead, and whether it may
/// have arrived.
pub type LeftOut = (String, Vec<String>, bool);

pub struct FnRunner {
    pub run: Box<RunFn>,
    pub resume: Box<ResumeFn>,
    /// What the host recorded as friction.
    pub friction: Mutex<Vec<FrictionNote>>,
    pub left_out: Mutex<Vec<LeftOut>>,
    /// The conversation and words of each answer the host said arrived.
    pub arrived: Mutex<Vec<(String, Said)>>,
    /// What the host said each of those had read.
    pub arrived_read: Mutex<Vec<Option<Vec<String>>>>,
    /// Whether its turns wrote to the chat with `send_message`.
    pub wrote: std::sync::atomic::AtomicBool,
    /// The one turn that did, when it matters which.
    pub wrote_as: Mutex<Option<String>>,
    /// Says whether what runs should wait, and what it was asked about.
    pub judge: Mutex<Arc<JudgeFn>>,
    pub judged: Mutex<Vec<Running>>,
    /// The background jobs that run, and which of them were held.
    pub jobs: Mutex<Vec<RunningJob>>,
    /// How often they were listed.
    pub listed: std::sync::atomic::AtomicUsize,
    pub held: Mutex<Vec<Hold>>,
    /// How often they were told to go on.
    pub let_go: std::sync::atomic::AtomicUsize,
    /// Which jobs were held last, when only some were to be.
    pub those: Mutex<Option<Vec<String>>>,
    /// Which the daemon was to say are held, and whether a turn that sees it comes.
    pub told_apart: Mutex<Vec<(Vec<String>, bool)>>,
    /// Where holding them waits, when the test sets it.
    pub holding: Mutex<Option<Arc<Gate>>>,
    /// Where listing them waits, when the test sets it.
    pub listing: Mutex<Option<Arc<Gate>>>,
    /// The tool calls its side turns made, when that is known.
    pub did: Mutex<Option<Vec<String>>>,
}

impl FnRunner {
    pub fn new(
        run: impl Fn(&TurnRequest, &mut dyn FnMut(&str)) -> TurnReply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            run: Box::new(run),
            resume: Box::new(|_| TurnReply::Silent),
            friction: Mutex::default(),
            left_out: Mutex::default(),
            arrived: Mutex::default(),
            arrived_read: Mutex::default(),
            wrote: false.into(),
            wrote_as: Mutex::default(),
            judge: Mutex::new(Arc::new(|_| Wait::No)),
            judged: Mutex::default(),
            jobs: Mutex::default(),
            listed: 0.into(),
            held: Mutex::default(),
            let_go: 0.into(),
            told_apart: Mutex::default(),
            those: Mutex::default(),
            holding: Mutex::default(),
            listing: Mutex::default(),
            did: Mutex::default(),
        })
    }
}

impl TurnRunner for FnRunner {
    fn already_sent(
        &self,
        _: &str,
        key: &str,
        _: &ReplyTo,
    ) -> Result<bool, String> {
        let which = self.wrote_as.lock().unwrap();
        let this = which.as_ref().is_none_or(|which| which == key);
        Ok(this && self.wrote.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn run(&self, req: &TurnRequest, on_delta: &mut dyn FnMut(&str)) -> TurnReply {
        (self.run)(req, on_delta)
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
    fn jobs(&self, _: &str) -> Vec<RunningJob> {
        let listing = self.listing.lock().unwrap().clone();
        if let Some(gate) = listing {
            gate.pass();
        }
        let jobs = self.jobs.lock().unwrap().clone();
        (self.listed).fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        jobs
    }
    fn did_beside(&self, _: &str, _: &str) -> Option<Vec<String>> {
        self.did.lock().unwrap().clone()
    }
    fn should_wait(&self, running: &Running) -> Wait {
        self.judged.lock().unwrap().push(running.clone());
        let judge = self.judge.lock().unwrap().clone();
        judge(running)
    }
    fn pause_jobs(&self, _: &str, which: Hold, those: Option<&[String]>) -> bool {
        let holding = self.holding.lock().unwrap().clone();
        if let Some(gate) = holding {
            gate.pass();
        }
        self.held.lock().unwrap().push(which);
        *self.those.lock().unwrap() = those.map(<[String]>::to_vec);
        !self.jobs.lock().unwrap().is_empty()
    }
    fn say_jobs_held(&self, _: &str, those: &[String], comes: bool, to: Option<&ReplyTo>) {
        assert_eq!(to.unwrap().conversation_id, "c1");
        let mut told = self.told_apart.lock().unwrap();
        told.push((those.to_vec(), comes));
    }
    fn carry_on_jobs(&self, _: &str) {
        (self.let_go).fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn report_friction(&self, note: &FrictionNote) {
        self.friction.lock().unwrap().push(note.clone());
    }
}

pub fn echo_runner() -> Arc<FnRunner> {
    FnRunner::new(|req, _| TurnReply::Text(format!("echo: {}", req.text)))
}

pub fn text_caps() -> Capabilities {
    Capabilities::default()
}
