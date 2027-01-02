//! Bearer-token-authenticated loopback HTTP/1.1 + RFC 6455 WebSocket Control API (`127.0.0.1`)
//! for `ouro-daemon`, serving Ouro Actions, Ouro Composed UI JSON trees (`structuredContent.ouro`),
//! live `WS /v1/events`, and the typed [`ControlClient`] used by `ouro-cli` and companion apps.

#![deny(clippy::disallowed_methods)]

use crate::hands::outbound_record::{Delivery, SessionRecord};
use crate::heart::launchd;
use crate::heart::scheduler::{BackgroundScheduler, SchedulerConfig, SchedulerHandle};
use crate::{
    Daemon, DaemonError, ENGINE_NAME, ENGINE_VERSION, LaneExecutorRegistry, TrustSource,
    TurnReport, TurnRequest,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
mod turns;

use ouro_arc::{DEFAULT_BACKUP_KEEP, MAX_BACKUP_KEEP, OnlineBackupReceipt};
use ouro_core::accept::{AcceptLoop, bind_loopback, finish_refusal};
use ouro_core::exec::effective_trust;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::TurnError;
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    NotYet, OsRng, Trust, random_hex,
};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_host::steer::{ActiveTurn, SteerError};
use ouro_sense_sdk::polled::PolledStream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use turns::{ApiTurn, ApiTurns, TurnHandle, Which};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_HEADER_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_CONNECTIONS: usize = 64;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const DESCRIPTOR_REL_PATH: &str = "state/daemon.json";
/// How long a streamed turn with nothing new to say waits before it sends an SSE comment, so
/// the client's read timeout sees the connection alive while a tool or the model takes its time.
const STREAM_HEARTBEAT: Duration = Duration::from_secs(15);
/// The longest tool error a `tool_end` event carries.
const TOOL_ERROR_CHARS: usize = 300;

/// Machine-local runtime descriptor for a running `ouro-daemon` (`<bundle>/state/daemon.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonDescriptor {
    pub pid: u32,
    pub addr: String,
    pub token: String,
    pub agent: String,
    pub started_at_ms: u64,
    #[cfg(unix)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_start_token: Option<u64>,
    #[cfg(windows)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_process: Option<WindowsDaemonProcess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sense_socket: Option<String>,
    /// The sense socket file's id on Windows (`<volume>:<id>` in hex), so a later daemon removes
    /// only that very file after this one dies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sense_socket_id: Option<String>,
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsDaemonProcess {
    identity: ouro_sandbox::WindowsProcessIdentity,
    bundle_id: Option<String>,
}

/// The id of the folder `path` leads to, the same through a link to it.
#[cfg(windows)]
fn folder_id(path: &Path) -> Option<String> {
    let folder = match path.canonicalize() {
        Ok(folder) => folder,
        // Some virtual drives can't resolve a path, but still give a folder its id.
        Err(_) if !path.is_symlink() => path.to_path_buf(),
        Err(_) => return None,
    };
    Some(ouro_sandbox::windows_file(&folder).ok()?.id_text())
}

impl DaemonDescriptor {
    pub fn path_for(bundle_root: &Path) -> PathBuf {
        bundle_root.join(DESCRIPTOR_REL_PATH)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    #[cfg(unix)]
    pub fn unix_process_gone(&self) -> bool {
        ouro_sandbox::inspect_exactly(self.pid).is_ok_and(|found| {
            found.is_none_or(|process| {
                process.zombie
                    || self
                        .process_start_token
                        .is_some_and(|started| process.start_token != started)
            })
        })
    }

    /// Only a positive identification lets a new daemon take over a stale Windows socket.
    #[cfg(windows)]
    pub fn windows_process_gone(&self) -> bool {
        use ouro_sandbox::WindowsProcess;
        match ouro_sandbox::windows_process(self.pid) {
            WindowsProcess::Gone => true,
            WindowsProcess::Unknown => false,
            WindowsProcess::Running => self.windows_process.as_ref().is_some_and(|owner| {
                owner
                    .identity
                    .replaced(self.pid, crate::heart::copies::host_id())
            }),
        }
    }

    /// Whether this record can lead to the daemon of the bundle at `root`: its process hasn't
    /// provably ended, and it isn't provably another folder's. One nobody can place may be this
    /// folder's own, so it counts as running.
    #[cfg(windows)]
    pub fn may_contact(&self, root: &Path) -> bool {
        self.recorded_for(root) != Some(false) && !self.windows_process_gone()
    }

    /// Whether this record is known to be the bundle's own, for stopping its daemon or removing
    /// what it left.
    #[cfg(windows)]
    pub fn belongs_to_bundle(&self, root: &Path) -> bool {
        // A daemon without a sense socket or a folder id recorded nothing to compare.
        self.recorded_for(root)
            .unwrap_or(self.recorded_bundle_id().is_none() && self.sense_socket.is_none())
    }

    #[cfg(windows)]
    fn recorded_bundle_id(&self) -> Option<&str> {
        self.windows_process.as_ref()?.bundle_id.as_deref()
    }

    /// Whether the bundle at `root` is the one this record was written for; `None` when that
    /// can't be told.
    #[cfg(windows)]
    fn recorded_for(&self, root: &Path) -> Option<bool> {
        if let Some(id) = self.recorded_bundle_id() {
            // Earlier daemons started through a link recorded the link's own id.
            return Some(
                folder_id(root)? == id
                    || ouro_sandbox::windows_file(root).is_ok_and(|link| link.id_text() == id),
            );
        }
        let socket = Path::new(self.sense_socket.as_deref()?);
        if socket.strip_prefix(root).is_ok_and(|relative| {
            relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        }) {
            return Some(true);
        }
        // A custom socket can be anywhere, so one outside the bundle proves nothing, unless it's
        // where another bundle keeps its own. Ids tell that from this folder by another path.
        let other = socket.parent()?.parent()?;
        if crate::default_sense_socket_path(other) != socket || !other.join("agent.json").is_file()
        {
            return None;
        }
        (folder_id(other)? != folder_id(root)?).then_some(false)
    }

    /// Keep a new daemon from publishing a replacement between the comparison and removal.
    #[cfg(windows)]
    pub fn remove_if_current(&self, root: &Path) -> std::io::Result<()> {
        self.remove_if_current_with(root, |path| std::fs::remove_file(path))
    }

    #[cfg(windows)]
    fn remove_if_current_with(
        &self,
        root: &Path,
        remove: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let path = Self::path_for(root);
        match path.try_exists() {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => {
                if matches!(path.try_exists(), Ok(false)) {
                    return Ok(());
                }
                return Err(error);
            }
        }
        let lock = match Startup::lock(root) {
            Ok(lock) => lock,
            Err(_) if matches!(path.try_exists(), Ok(false)) => return Ok(()),
            Err(error) => return Err(error),
        };
        if read_descriptor(root).as_ref() != Some(self) {
            if !path.try_exists()? {
                return Ok(());
            }
            return Err(std::io::Error::other("the daemon record changed"));
        }
        if let Err(error) = remove(&path)
            && path.try_exists()?
        {
            return Err(error);
        }
        drop(lock);
        Ok(())
    }
}

pub fn write_descriptor(bundle_root: &Path, desc: &DaemonDescriptor) -> std::io::Result<PathBuf> {
    let path = DaemonDescriptor::path_for(bundle_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(desc)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(&body)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn read_descriptor(bundle_root: &Path) -> Option<DaemonDescriptor> {
    let text = std::fs::read_to_string(DaemonDescriptor::path_for(bundle_root)).ok()?;
    serde_json::from_str(&text).ok()
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonPhase {
    #[default]
    Starting,
    Running,
    Stopping,
}

#[derive(Serialize, Deserialize)]
struct StartupOwner(u32, u64, #[serde(default)] DaemonPhase);

/// The foreground process holds this from preparation through its final cleanup.
/// A lock alone could belong to another program. Its owner's identity lives beside it because
/// Windows doesn't allow a second process to read an exclusively locked file.
pub struct Startup {
    _lock: StartupLock,
    owner: PathBuf,
    identity: (u32, u64),
}

struct StartupLock(std::fs::File);

impl StartupLock {
    fn held(file: std::fs::File) -> bool {
        match file.try_lock_shared() {
            Ok(()) => {
                let _probe = Self(file);
                false
            }
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(_)) => false,
        }
    }
}

impl Drop for StartupLock {
    fn drop(&mut self) {
        // A fork can retain a copy during setup, including before the owner is written.
        let _ = self.0.unlock();
    }
}

impl Startup {
    const LOCK: &str = "state/daemon.starting";
    const OWNER: &str = "state/daemon.starting.owner";

    fn lock(root: &Path) -> std::io::Result<StartupLock> {
        let lock = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(Self::LOCK))?;
        lock.try_lock()?;
        Ok(StartupLock(lock))
    }

    pub fn begin(root: &Path) -> std::io::Result<Self> {
        let state = root.join("state");
        std::fs::create_dir_all(&state)?;
        let lock = Self::lock(root)?;
        let pid = std::process::id();
        let identity =
            ouro_sandbox::inspect_exactly(pid).map(|info| info.map(|info| (pid, info.start_token)));
        Self::begin_identified(root, lock, identity)
    }

    fn begin_identified(
        root: &Path,
        lock: StartupLock,
        identity: std::io::Result<Option<(u32, u64)>>,
    ) -> std::io::Result<Self> {
        let (pid, start_token) = identity?
            .ok_or_else(|| std::io::Error::other("cannot identify the starting process"))?;
        let owner = root.join(Self::OWNER);
        let mut starting = Self {
            _lock: lock,
            owner,
            identity: (pid, start_token),
        };
        starting.set_phase(DaemonPhase::Starting)?;
        Ok(starting)
    }

    pub fn set_phase(&mut self, phase: DaemonPhase) -> std::io::Result<()> {
        let mut stamp = tempfile::NamedTempFile::new_in(
            self.owner
                .parent()
                .ok_or_else(|| std::io::Error::other("no state folder"))?,
        )?;
        serde_json::to_writer(
            &mut stamp,
            &StartupOwner(self.identity.0, self.identity.1, phase),
        )?;
        crate::interruptions::replace(stamp, &self.owner)
    }

    pub fn in_progress(root: &Path) -> bool {
        matches!(Self::active(root), Some((_, DaemonPhase::Starting)))
    }

    pub fn active(root: &Path) -> Option<(u32, DaemonPhase)> {
        let bytes = std::fs::read(root.join(Self::OWNER)).ok()?;
        let StartupOwner(pid, started, phase) = serde_json::from_slice(&bytes).ok()?;
        // The lock alone answers when the process can't be looked at.
        let runs = ouro_sandbox::inspect_exactly(pid).map_or(true, |found| {
            found.is_some_and(|p| !p.zombie && p.start_token == started)
        });
        (runs && Self::held(root)).then_some((pid, phase))
    }

    /// The process that is starting the daemon, while one is.
    pub fn starter(root: &Path) -> Option<Starter> {
        let owner = std::fs::read(root.join(Self::OWNER)).ok()?;
        let StartupOwner(pid, started, _) = serde_json::from_slice(&owner).ok()?;
        matches!(Self::active(root), Some((p, DaemonPhase::Starting)) if p == pid)
            .then_some(Starter { pid, started })
    }

    /// Whether any program holds the lock.
    pub fn held(root: &Path) -> bool {
        std::fs::File::open(root.join(Self::LOCK)).is_ok_and(StartupLock::held)
    }
}

/// A process that was starting a daemon.
pub struct Starter {
    pub pid: u32,
    started: u64,
}

impl Starter {
    /// Whether it has ended. A process lets go of the lock a moment before that, so a free lock
    /// alone doesn't show it.
    pub fn is_gone(&self, root: &Path) -> bool {
        if Startup::active(root).is_some_and(|(pid, _)| pid == self.pid) {
            return false;
        }
        ouro_sandbox::inspect_exactly(self.pid).map_or(true, |found| {
            found.is_none_or(|p| p.zombie || p.start_token != self.started)
        })
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.owner);
    }
}

/// Removes the descriptor the daemon at `pid` wrote; another daemon's stays, or nothing could
/// find that daemon any more.
pub fn remove_descriptor(bundle_root: &Path, pid: u32) {
    if read_descriptor(bundle_root).is_some_and(|desc| desc.pid == pid) {
        let _ = std::fs::remove_file(DaemonDescriptor::path_for(bundle_root));
    }
}

/// Broadcast bus delivering live JSON event frames to every connected `WS /v1/events` subscriber.
#[derive(Default)]
pub struct EventBus {
    subscribers: Mutex<Vec<(u64, Sender<String>)>>,
    next_id: AtomicU64,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self) -> (u64, mpsc::Receiver<String>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, tx));
        (id, rx)
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(sub_id, _)| *sub_id != id);
    }

    pub fn publish(&self, event_type: &str, payload: Value, ts_ms: u64) {
        let frame = json!({
            "type": event_type,
            "ts_ms": ts_ms,
            "data": payload,
        })
        .to_string();
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, tx)| tx.send(frame.clone()).is_ok());
    }

    pub fn close_all(&self) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub struct ControlConfig {
    pub bind_addr: String,
    /// Optional pre-seeded bearer token; if `None`, a 32-byte random hex token is minted.
    pub bearer_token: Option<String>,
    /// When true, writes `<bundle>/state/daemon.json` on bind and removes it on shutdown.
    pub write_descriptor: bool,
    pub default_lane: LaneName,
    /// Optional Unix domain socket path served by `SenseSocketServer` for out-of-process senses.
    pub sense_socket: Option<String>,
    /// The id of the socket file that server bound (`SenseSocketServer::socket_id`), recorded in
    /// `state/daemon.json`.
    pub sense_socket_id: Option<String>,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:0".into(),
            bearer_token: None,
            write_descriptor: true,
            default_lane: LaneName::Outward,
            sense_socket: None,
            sense_socket_id: None,
        }
    }
}

struct ServerState {
    daemon: Arc<Daemon>,
    installation: Option<crate::installation::Installation>,
    lanes: LaneExecutorRegistry,
    sense_host: Option<Host>,
    sense_socket: Option<String>,
    token: String,
    default_lane: LaneName,
    started_at_ms: u64,
    events: Arc<EventBus>,
    stop: Arc<AtomicBool>,
    accept: OnceLock<AcceptLoop>,
    write_descriptor: bool,
    scheduler: Mutex<Option<SchedulerHandle>>,
    /// The turns the Control API runs, so `POST /v1/turns/{session}/cancel` can stop them.
    turns: ApiTurns,
    /// When this daemon ends by itself, once it has let its turns go ([`let_go`]).
    ends_at: Mutex<Option<Instant>>,
}

impl ServerState {
    fn full_disk_access(&self) -> Option<&'static str> {
        let home = ouro_mind::bundle::user_home_dir()?;
        crate::installation::full_disk_access(&home, self.daemon.bundle().root())
    }

    fn request_shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        self.daemon.foreground_exits.shutdown();
        self.daemon.stopping.cancel();
        // A task's turn may be waiting on another machine.
        if let Some(copies) = self.daemon.copies() {
            copies.stop_calls();
        }
        if let Some(sched) = self
            .scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            sched.stop();
        }
        let _ = self.daemon.flush_snapshots_now();
        self.daemon.detach_sense_host();
        self.events.publish(
            "shutdown",
            json!({"ok": true}),
            self.daemon.clock().now_ms(),
        );
        self.events.close_all();
        if self.write_descriptor {
            remove_descriptor(self.daemon.bundle().root(), std::process::id());
        }
        if let Some(accept) = self.accept.get() {
            accept.stop();
        }
    }
}

pub struct ControlServer {
    addr: SocketAddr,
    token: String,
    state: Arc<ServerState>,
}

impl ControlServer {
    /// Starts the bearer-token-authenticated loopback HTTP/WebSocket Control API server with
    /// `model` as the executor for `config.default_lane`; the other lane gets its own, as
    /// [`Daemon::lane_executors_for`] describes. Refuses any non-loopback bind address.
    pub fn start(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        sense_host: Option<Host>,
        config: ControlConfig,
    ) -> std::result::Result<Self, DaemonError> {
        let lanes = daemon.lane_executors_for(config.default_lane, model);
        #[cfg(windows)]
        let starting = Arc::clone(&daemon);
        let server = Self::start_with_lanes(daemon, lanes, sense_host, config);
        #[cfg(windows)]
        if server.is_err() {
            starting.foreground_exits.shutdown();
        }
        server
    }

    /// Starts the Control API server, running every turn, approval, action and scheduled run on
    /// the executor for its own lane. Refuses any non-loopback bind address.
    pub fn start_with_lanes(
        daemon: Arc<Daemon>,
        lanes: LaneExecutorRegistry,
        sense_host: Option<Host>,
        config: ControlConfig,
    ) -> std::result::Result<Self, DaemonError> {
        let listener =
            bind_loopback(&config.bind_addr).map_err(|e| DaemonError::Address(e.to_string()))?;
        let addr = listener
            .local_addr()
            .map_err(|e| DaemonError::ControlApi(format!("local_addr failed: {e}")))?;

        let token = config
            .bearer_token
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| random_hex(&OsRng, 32));
        daemon.redactor().add_vault_value(&token);

        if let Some(ref host) = sense_host {
            daemon.attach_sense_host(host.clone());
        }
        daemon.set_lane_executors(lanes.clone());
        let interrupted = crate::sense_bridge::once_free(&daemon, || daemon.turns_cut_off())?;
        let started_at_ms = daemon.clock().now_ms();
        // Before the turns that wait for them go on.
        resume_subagents(&daemon);
        let stop = Arc::new(AtomicBool::new(false));
        let events = Arc::new(EventBus::new());
        let sense_socket = config.sense_socket.clone();
        let state = Arc::new(ServerState {
            daemon: Arc::clone(&daemon),
            installation: crate::installation::Installation::capture(),
            lanes: lanes.clone(),
            sense_host,
            sense_socket: sense_socket.clone(),
            token: token.clone(),
            default_lane: config.default_lane,
            started_at_ms,
            events: Arc::clone(&events),
            // Keep listening until request_shutdown joins the scheduler. A refused connection
            // tells `up` the old daemon is gone, even if its process id is still in use.
            stop: Arc::default(),
            accept: OnceLock::new(),
            write_descriptor: config.write_descriptor,
            scheduler: Mutex::new(None),
            turns: ApiTurns::default(),
            ends_at: Mutex::default(),
        });

        // It has kept nobody waiting yet.
        state.daemon.progress.answered(started_at_ms);

        // Notes a grant, so a build that loses it can tell.
        state.full_disk_access();

        if config.write_descriptor {
            let desc = DaemonDescriptor {
                pid: std::process::id(),
                addr: addr.to_string(),
                token: token.clone(),
                agent: daemon.bundle().agent.name.clone(),
                started_at_ms,
                #[cfg(unix)]
                process_start_token: Some(
                    ouro_sandbox::inspect_exactly(std::process::id())
                        .map_err(|e| {
                            DaemonError::ControlApi(format!("cannot identify daemon process: {e}"))
                        })?
                        .ok_or_else(|| {
                            DaemonError::ControlApi("cannot find daemon process".into())
                        })?
                        .start_token,
                ),
                #[cfg(windows)]
                windows_process: Some(WindowsDaemonProcess {
                    identity: ouro_sandbox::WindowsProcessIdentity::current(
                        crate::heart::copies::host_id(),
                    ),
                    bundle_id: folder_id(daemon.bundle().root()),
                }),
                sense_socket_id: config.sense_socket_id.clone(),
                sense_socket,
            };
            write_descriptor(daemon.bundle().root(), &desc).map_err(|e| {
                DaemonError::ControlApi(format!("failed writing daemon descriptor: {e}"))
            })?;
            daemon.begin_run(started_at_ms);
            // A minder can look from here on.
            let shown = Arc::downgrade(&state);
            std::thread::spawn(move || show_progress(&shown));
        }

        let sched_handle =
            BackgroundScheduler::with_lanes(Arc::clone(&daemon), lanes, SchedulerConfig::default())
                .with_events(events)
                .spawn();
        *state
            .scheduler
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sched_handle);

        resume_turns(&state, interrupted);
        let swept = Arc::downgrade(&state);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(turns::SWEEP_EVERY);
                match swept.upgrade() {
                    Some(state) if !state.stop.load(Ordering::SeqCst) => turns::sweep(&state),
                    _ => return,
                }
            }
        });
        let watched = Arc::downgrade(&state);
        #[cfg(not(windows))]
        std::thread::spawn(move || recheck_turns(&watched, RECHECK_TURNS));
        #[cfg(windows)]
        std::thread::spawn(move || {
            loop {
                recheck_turns(&watched, RECHECK_TURNS);
                let Some(state) = watched.upgrade() else {
                    return;
                };
                if state.stop.load(Ordering::SeqCst)
                    || !state.daemon.foreground_exits.wait_for_pending()
                {
                    return;
                }
            }
        });

        let (conn_state, busy) = (Arc::clone(&state), Arc::clone(&state));
        let accept = AcceptLoop::start(
            listener,
            stop,
            MAX_CONNECTIONS,
            move |stream| {
                busy.daemon.progress.answered(busy.daemon.clock().now_ms());
                let _ = write_http(
                    &stream,
                    &HttpResp::json(
                        503,
                        "Service Unavailable",
                        &json!({"error": {"code": "overloaded", "message": "too many concurrent control connections"}}),
                    ),
                );
            },
            move |stream| handle_connection(&conn_state, stream),
        )
        .map_err(|e| DaemonError::ControlApi(format!("cannot serve `{addr}`: {e}")))?;
        let _ = state.accept.set(accept);
        // A stop asked for before that found nothing to close.
        if state.stop.load(Ordering::SeqCst)
            && let Some(accept) = state.accept.get()
        {
            accept.stop();
        }

        Ok(Self { addr, token, state })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}/v1/events", self.addr)
    }

    pub fn bearer_token(&self) -> &str {
        &self.token
    }

    pub fn events(&self) -> Arc<EventBus> {
        Arc::clone(&self.state.events)
    }

    pub fn is_stopped(&self) -> bool {
        self.is_stopping() && self.state.accept.get().is_some_and(AcceptLoop::is_stopped)
    }

    pub fn is_stopping(&self) -> bool {
        self.state.stop.load(Ordering::SeqCst)
    }

    /// Whether this daemon was asked to let its turns go, so that it starts nothing new.
    pub fn is_letting_go(&self) -> bool {
        self.state.daemon.leaving.is_cancelled()
    }

    /// Whether this daemon let its turns go for a restart that then never stopped it. It takes no
    /// work any more, so whoever runs it should end it, for launchd to start the next one. One that
    /// was asked to stop ends by itself once its last turns are done.
    pub fn is_left_over(&self) -> bool {
        !self.is_stopping() && lock(&self.state.ends_at).is_some_and(|at| Instant::now() >= at)
    }

    pub fn client(&self) -> ControlClient {
        ControlClient::new(self.base_url(), self.token.clone())
    }

    pub fn shutdown(&mut self) {
        self.state.request_shutdown();
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Keeps `state/progress.json` up to date until the daemon stops.
fn show_progress(shown: &Weak<ServerState>) {
    let mut failed = false;
    if let Some(state) = shown.upgrade() {
        let daemon = &state.daemon;
        daemon.progress.carry_settled_run(daemon.bundle().root());
    }
    while let Some(state) = shown.upgrade() {
        if state.stop.load(Ordering::SeqCst) {
            return;
        }
        let daemon = &state.daemon;
        let (bundle, clock) = (daemon.bundle(), daemon.clock());
        let wrote = daemon
            .progress
            .write(bundle.root(), state.started_at_ms, || clock.now_ms());
        // Told once, not at every try. A minder sees by the record's age that it is behind.
        if let (Err(error), false) = (&wrote, failed) {
            let now = clock.now_ms();
            daemon.telemetry_sink().emit(
                TelemetryEvent::new("control_api", "progress_not_written", Level::Warn, now)
                    .attr("error", error.to_string()),
            );
        }
        failed = wrote.is_err();
        let up_ms = clock.now_ms().saturating_sub(state.started_at_ms);
        drop(state);
        std::thread::sleep(crate::heart::progress::next_writing(up_ms));
    }
}

struct HttpReq {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpReq {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct HttpResp {
    code: u16,
    reason: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn json(code: u16, reason: &'static str, value: &Value) -> Self {
        Self {
            code,
            reason,
            headers: vec![("Content-Type", "application/json".into())],
            body: serde_json::to_vec(value).unwrap_or_default(),
        }
    }

    fn err(code: u16, reason: &'static str, slug: &str, message: &str) -> Self {
        Self::json(
            code,
            reason,
            &json!({"ok": false, "error": {"code": slug, "message": message}}),
        )
    }
}

fn write_http(mut stream: &TcpStream, resp: &HttpResp) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.code, resp.reason);
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        resp.body.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

fn read_line_capped(reader: &mut BufReader<PolledStream>) -> std::result::Result<String, HttpResp> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take(MAX_HEADER_LINE as u64 + 1)
        .read_line(&mut line)
        .map_err(|_| HttpResp::err(400, "Bad Request", "bad_request", "connection closed"))?;
    if n == 0 {
        return Err(HttpResp::err(
            400,
            "Bad Request",
            "bad_request",
            "empty request",
        ));
    }
    if line.len() > MAX_HEADER_LINE {
        return Err(HttpResp::err(
            431,
            "Request Header Fields Too Large",
            "header_too_large",
            "header line exceeded limit",
        ));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn read_http_request(
    reader: &mut BufReader<PolledStream>,
) -> std::result::Result<HttpReq, HttpResp> {
    let req_line = read_line_capped(reader)?;
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpResp::err(
            400,
            "Bad Request",
            "bad_request",
            "malformed HTTP request line",
        ));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpResp::err(
            505,
            "HTTP Version Not Supported",
            "http_version",
            "only HTTP/1.x is supported",
        ));
    }
    let mut headers = Vec::new();
    loop {
        let line = read_line_capped(reader)?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HttpResp::err(
                431,
                "Request Header Fields Too Large",
                "too_many_headers",
                "header count exceeded limit",
            ));
        }
        let (k, v) = line.split_once(':').ok_or_else(|| {
            HttpResp::err(400, "Bad Request", "bad_header", "malformed HTTP header")
        })?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let path = target
        .split_once('?')
        .map_or(target, |(p, _)| p)
        .to_string();
    let mut req = HttpReq {
        method: method.to_string(),
        path,
        headers,
        body: Vec::new(),
    };
    if let Some(len_str) = req.header("content-length") {
        let len = len_str.parse::<usize>().map_err(|_| {
            HttpResp::err(
                400,
                "Bad Request",
                "bad_content_length",
                "invalid Content-Length",
            )
        })?;
        if len > MAX_BODY_BYTES {
            return Err(HttpResp::err(
                413,
                "Payload Too Large",
                "payload_too_large",
                "request body exceeded 1 MiB cap",
            ));
        }
        let mut body = vec![0u8; len];
        reader
            .read_exact(&mut body)
            .map_err(|_| HttpResp::err(400, "Bad Request", "truncated_body", "truncated body"))?;
        req.body = body;
    }
    Ok(req)
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim();
    if bare.is_empty()
        || bare.contains('@')
        || bare.contains('/')
        || bare.contains('\\')
        || bare.bytes().any(|b| b.is_ascii_whitespace())
    {
        return false;
    }
    if let Some(rest) = bare.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr != "::1" {
            return false;
        }
        return after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|port| port.parse::<u16>().is_ok());
    }
    let (name, port_ok) = match bare.split_once(':') {
        Some((h, port)) => (h, port.parse::<u16>().is_ok()),
        None => (bare, true),
    };
    if !port_ok {
        return false;
    }
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn origin_is_loopback(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.contains('@') || origin.contains('?') || origin.contains('#') {
        return false;
    }
    let Some(stripped) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .or_else(|| origin.strip_prefix("ws://"))
        .or_else(|| origin.strip_prefix("wss://"))
    else {
        return false;
    };
    let (authority, rest) = match stripped.split_once('/') {
        Some((a, r)) => (a, r),
        None => (stripped, ""),
    };
    rest.is_empty() && is_loopback_host(authority)
}

fn loopback_headers_ok(req: &HttpReq) -> bool {
    if let Some(host) = req.header("host")
        && !is_loopback_host(host)
    {
        return false;
    }
    if let Some(origin) = req.header("origin")
        && !origin_is_loopback(origin)
    {
        return false;
    }
    true
}

fn check_bearer(state: &ServerState, req: &HttpReq) -> bool {
    if let Some(auth) = req.header("authorization")
        && let Some(tok) = auth.strip_prefix("Bearer ")
        && ct_eq(tok.trim().as_bytes(), state.token.as_bytes())
    {
        return true;
    }
    false
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_connection(state: &Arc<ServerState>, stream: Arc<TcpStream>) {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
    let mut reader = BufReader::new(PolledStream::new(Arc::clone(&stream)));
    let req = match read_http_request(&mut reader) {
        Ok(r) => r,
        Err(resp) => {
            let _ = write_http(&stream, &resp);
            finish_refusal(&stream);
            return;
        }
    };
    if !loopback_headers_ok(&req) {
        let _ = write_http(
            &stream,
            &HttpResp::err(
                403,
                "Forbidden",
                "forbidden_origin",
                "Host and Origin must be loopback",
            ),
        );
        return;
    }
    if state.stop.load(Ordering::SeqCst) && check_bearer(state, &req) {
        let _ = write_http(
            &stream,
            &HttpResp::err(503, "Service Unavailable", "daemon_stopping", STOPPING),
        );
        return;
    }
    if req.path == "/v1/events"
        && req.method == "GET"
        && req
            .header("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    {
        if !check_bearer(state, &req) {
            let mut r = HttpResp::err(
                401,
                "Unauthorized",
                "unauthorized",
                "Authorization: Bearer <token> header is required for WS /v1/events",
            );
            r.headers.push(("WWW-Authenticate", "Bearer".into()));
            let _ = write_http(&stream, &r);
            return;
        }
        handle_websocket(state, &req, reader, stream);
        return;
    }
    if !check_bearer(state, &req) {
        let mut r = HttpResp::err(
            401,
            "Unauthorized",
            "unauthorized",
            "Authorization: Bearer <token> header is required",
        );
        r.headers.push(("WWW-Authenticate", "Bearer".into()));
        let _ = write_http(&stream, &r);
        return;
    }
    if req.method == "POST" && req.path.trim_end_matches('/') == "/v1/turns/stream" {
        stream_turn(state, &req, stream);
        return;
    }
    let resp = dispatch_http(state, &req, &stream);
    // Before it is sent: an asker that gave up is why a minder needs to know.
    state
        .daemon
        .progress
        .answered(state.daemon.clock().now_ms());
    let _ = write_http(&stream, &resp);
}

fn parse_json_body(body: &[u8]) -> std::result::Result<Value, HttpResp> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|e| {
        HttpResp::err(
            400,
            "Bad Request",
            "invalid_json",
            &format!("invalid JSON body: {e}"),
        )
    })
}

fn parse_lane_opt(v: Option<&str>, default: LaneName) -> std::result::Result<LaneName, HttpResp> {
    match v {
        None | Some("") => Ok(default),
        Some("outward") => Ok(LaneName::Outward),
        Some("inner") => Ok(LaneName::Inner),
        Some(other) => Err(HttpResp::err(
            400,
            "Bad Request",
            "invalid_lane",
            &format!("unknown lane `{other}`; use outward or inner"),
        )),
    }
}

/// The trust a request names, or `unnamed` when it names none.
fn parse_trust_opt(v: Option<&str>, unnamed: Trust) -> std::result::Result<Trust, HttpResp> {
    match v {
        None | Some("") => Ok(unnamed),
        Some(name) => Trust::parse(name).ok_or_else(|| {
            HttpResp::err(
                400,
                "Bad Request",
                "invalid_trust",
                &format!("unknown trust `{name}`"),
            )
        }),
    }
}

/// `keep` from a `POST /v1/backup` body (an empty body, `{}` or `{"keep": null}` means
/// [`DEFAULT_BACKUP_KEEP`]). Any other field is refused: a mistyped `keep` must not quietly
/// fall back to the default and remove backups the caller meant to keep.
fn parse_backup_keep(body: &Value) -> std::result::Result<usize, HttpResp> {
    let Some(fields) = body.as_object() else {
        return Err(HttpResp::err(
            400,
            "Bad Request",
            "invalid_body",
            &format!(
                "the body must be a JSON object such as {{\"keep\": {DEFAULT_BACKUP_KEEP}}}, or empty"
            ),
        ));
    };
    if let Some(other) = fields.keys().find(|k| k.as_str() != "keep") {
        return Err(HttpResp::err(
            400,
            "Bad Request",
            "invalid_body",
            &format!("unknown field `{other}`; the only field is `keep`"),
        ));
    }
    match fields.get("keep") {
        None | Some(Value::Null) => Ok(DEFAULT_BACKUP_KEEP),
        Some(keep) => keep
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_BACKUP_KEEP).contains(n))
            .ok_or_else(|| {
                HttpResp::err(
                    400,
                    "Bad Request",
                    "invalid_keep",
                    &format!(
                        "`keep` must be a whole number from 1 to {MAX_BACKUP_KEEP}: how many \
                         backups to keep, the new one included; leave it out to keep \
                         {DEFAULT_BACKUP_KEEP}"
                    ),
                )
            }),
    }
}

/// The `POST /v1/backup` reply: the receipt (`path`, `bytes`, `sha256`, `integrity_ok`,
/// `created_at_ms`, `keep`, `pruned`, and `prune_errors` when a removal failed), `ok`, and a
/// one-line `summary` naming the backup by its path in the bundle.
fn backup_reply(
    bundle_root: &Path,
    receipt: &OnlineBackupReceipt,
) -> std::result::Result<Value, DaemonError> {
    let mut reply = serde_json::to_value(receipt)
        .map_err(|e| DaemonError::ControlApi(format!("backup receipt: {e}")))?;
    let backup = &receipt.backup;
    let root = std::path::absolute(bundle_root).unwrap_or_else(|_| bundle_root.to_path_buf());
    let shown = backup.path.strip_prefix(&root).unwrap_or(&backup.path);
    let removed = match receipt.pruned.len() {
        0 => "none removed".to_string(),
        1 => "removed 1 old file".to_string(),
        n => format!("removed {n} old files"),
    };
    let backups = if receipt.keep == 1 {
        "backup"
    } else {
        "backups"
    };
    let mut summary = format!(
        "Backed up the live database to {}: {} bytes, integrity check ok. Keeps up to {} \
         {backups}; {removed}.",
        shown.display(),
        backup.bytes,
        receipt.keep
    );
    if !receipt.prune_errors.is_empty() {
        summary.push_str(&format!(
            " Could not remove {}; see `prune_errors`.",
            receipt.prune_errors.len()
        ));
    }
    reply["ok"] = json!(true);
    reply["summary"] = json!(summary);
    Ok(reply)
}

fn dispatch_http(state: &Arc<ServerState>, req: &HttpReq, client: &Arc<TcpStream>) -> HttpResp {
    let segs: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["v1", "health"]) => {
            let now = state.daemon.clock().now_ms();
            HttpResp::json(
                200,
                "OK",
                &json!({
                    "ok": true,
                    "status": "ok",
                    "engine": {"name": ENGINE_NAME, "version": ENGINE_VERSION, "commit": ouro_core::build::commit()},
                    "agent": state.daemon.bundle().agent.name,
                    "pid": std::process::id(),
                    "uptime_ms": now.saturating_sub(state.started_at_ms),
                    "paused": state.daemon.is_paused(),
                    // A minder outside asks whether the timers still move (`ouro-v2 mind`).
                    "scheduler_tick_ms_ago": state.daemon.progress.ticked_ms_ago(now),
                    // `ouro-v2 clone` restarts a daemon that started before `sync` was on.
                    "meets_copies": state.daemon.copies().is_some(),
                }),
            )
        }
        ("GET", ["v1", "status"]) => match state.daemon.status_with_host(state.sense_host.as_ref())
        {
            Ok(mut data) => {
                if let Some(files) = crate::process_files::snapshot() {
                    data["process_files"] = files;
                }
                if let Some(installation) = &state.installation {
                    installation.add_status(&mut data);
                }
                data["full_disk_access"] = json!(state.full_disk_access());
                if let Some(obj) = data.as_object_mut() {
                    if let Some(sock) = &state.sense_socket {
                        obj.insert("sense_socket".into(), json!(sock));
                    }
                    let now_ms = state.daemon.clock().now_ms();
                    let mut active = state.daemon.active_turns(state.sense_host.as_ref());
                    count_waiting(state, &mut active);
                    obj.insert("active_turns".into(), json!(active));
                    obj.insert(
                        "detached_turns".into(),
                        json!(state.turns.detached(&active, now_ms)),
                    );
                }
                HttpResp::json(200, "OK", &data)
            }
            Err(e) => HttpResp::err(500, "Internal Server Error", e.code(), &e.to_string()),
        },
        ("GET", ["v1", "conversations"]) => match state.daemon.list_conversations() {
            Ok(data) => HttpResp::json(200, "OK", &data),
            Err(e) => HttpResp::err(500, "Internal Server Error", e.code(), &e.to_string()),
        },
        ("GET", ["v1", "conversations", id]) => {
            let session = percent_decode(id);
            match state.daemon.read_conversation(&session) {
                Ok(data) => HttpResp::json(200, "OK", &data),
                Err(e) => HttpResp::err(500, "Internal Server Error", e.code(), &e.to_string()),
            }
        }
        ("POST", ["v1", "conversations", id, "messages"]) => {
            let session = percent_decode(id);
            let turn_req = match parse_json_body(&req.body)
                .and_then(|body| turn_request(state, &session, &body))
            {
                Ok(r) => r,
                Err(r) => return r,
            };
            let lane = turn_req.lane;
            state.events.publish(
                "turn_started",
                json!({"session": session, "lane": lane.as_str()}),
                state.daemon.clock().now_ms(),
            );
            let turn = listed(state, &turn_req, client);
            let model = turn_model(&turn, state.lanes.executor(lane), None);
            let ran = state.daemon.run_turn_arc(&turn_req, model);
            let gone = turn.ended(&state.daemon, completed(&ran));
            match ran {
                Ok(report) => {
                    let payload = finished_turn(state, &report, &session);
                    HttpResp::json(200, "OK", &payload)
                }
                Err(e) => {
                    let _ = if gone {
                        state.daemon.unheard_turn_failed(&turn_req, &e)
                    } else {
                        state.daemon.heard_turn_failed(&turn_req, &e)
                    };
                    let status = match e {
                        DaemonError::BundleNotReady(_) | DaemonError::LaneIncomplete(_) => 409,
                        _ => 500,
                    };
                    let reason = if status == 409 {
                        "Conflict"
                    } else {
                        "Internal Server Error"
                    };
                    HttpResp::err(status, reason, e.code(), &e.to_string())
                }
            }
        }
        ("POST", ["v1", "turns", session, "steer"]) => {
            let session = percent_decode(session);
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(text) = body
                .get("text")
                .or_else(|| body.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return HttpResp::err(
                    400,
                    "Bad Request",
                    "missing_text",
                    "`text` (non-empty string) is required: the guidance for the running turn",
                );
            };
            match state
                .daemon
                .steer_turn(state.sense_host.as_ref(), &session, text)
            {
                Ok(receipt) => {
                    state.events.publish(
                        "turn_steered",
                        json!({"session": receipt.session_id}),
                        state.daemon.clock().now_ms(),
                    );
                    HttpResp::json(
                        202,
                        "Accepted",
                        &json!({
                            "ok": true,
                            "session": receipt.session_id,
                            "state": "queued",
                            "summary": "Queued for the running turn: it sees this before its next model step or consequential tool call. If the turn ends first, the guidance is reported as `steer_undelivered` and not run; send it as a message then.",
                        }),
                    )
                }
                Err(e @ SteerError::Blank) => {
                    HttpResp::err(400, "Bad Request", "missing_text", &e.to_string())
                }
                Err(e @ SteerError::NotSteerable(_)) => {
                    HttpResp::err(409, "Conflict", "not_steerable", &e.to_string())
                }
            }
        }
        ("POST", ["v1", "turns", session, "cancel"]) => {
            let asked = percent_decode(session);
            let session = state.daemon.canonical_session(&asked).into_owned();
            // A client that names no turn may send no body.
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let only = body["inbound_key"].as_str();
            HttpResp::json(200, "OK", &cancel_turn(state, &session, only))
        }
        ("POST", ["v1", "usage"]) => {
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let text = |k: &str| {
                body.get(k)
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
            };
            let (Some(kind), Some(surface), Some(ok)) = (
                text("kind"),
                text("surface"),
                body.get("ok").and_then(Value::as_bool),
            ) else {
                return HttpResp::err(
                    400,
                    "Bad Request",
                    "invalid_usage",
                    "a surface use needs `kind` and `surface` (non-empty strings) and `ok` (true or false); `session` is optional",
                );
            };
            state.daemon.telemetry_sink().emit(
                TelemetryEvent::new(
                    "control",
                    "surface_use",
                    Level::Debug,
                    state.daemon.clock().now_ms(),
                )
                .attr("kind", kind)
                .attr("surface", surface)
                .attr("ok", ok)
                .attr("session_id", text("session").unwrap_or("")),
            );
            HttpResp::json(200, "OK", &json!({"ok": true}))
        }
        ("POST", ["v1", "backup"]) => {
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let keep = match parse_backup_keep(&body) {
                Ok(k) => k,
                Err(r) => return r,
            };
            // A read-only copy beside the store's own connection: turns, senses and the
            // scheduler keep writing while it runs.
            let now_ms = state.daemon.clock().now_ms();
            let made = state
                .daemon
                .arc_store()
                .and_then(|store| Ok(store.online_backup_at(keep, now_ms)?))
                .and_then(|receipt| {
                    let reply = backup_reply(state.daemon.bundle().root(), &receipt)?;
                    Ok((receipt, reply))
                });
            match made {
                Ok((receipt, reply)) => {
                    state.daemon.telemetry_sink().emit(
                        TelemetryEvent::new("control_api", "backup_created", Level::Info, now_ms)
                            .attr("bytes", receipt.backup.bytes)
                            .attr("keep", receipt.keep)
                            .attr("pruned", receipt.pruned.len())
                            .attr("prune_errors", receipt.prune_errors.len()),
                    );
                    state.events.publish(
                        "backup_created",
                        json!({
                            "path": reply["path"],
                            "bytes": receipt.backup.bytes,
                            "sha256": receipt.backup.sha256,
                            "keep": receipt.keep,
                            "pruned": receipt.pruned.len(),
                        }),
                        now_ms,
                    );
                    HttpResp::json(200, "OK", &reply)
                }
                Err(e) => {
                    state.daemon.telemetry_sink().emit(
                        TelemetryEvent::new("control_api", "backup_failed", Level::Error, now_ms)
                            .attr("error", e.to_string()),
                    );
                    HttpResp::err(
                        500,
                        "Internal Server Error",
                        "backup_failed",
                        &e.to_string(),
                    )
                }
            }
        }
        ("GET", ["v1", "obligations"]) => match state.daemon.promises_whole() {
            Ok(mut data) => {
                data["cares_page"] = state.daemon.cares_page();
                HttpResp::json(200, "OK", &data)
            }
            Err(e) => HttpResp::err(500, "Internal Server Error", e.code(), &e.to_string()),
        },
        ("POST", ["v1", "mcp", "sign-ins"]) => {
            let servers = state.daemon.mcp_tools();
            let ask: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if ask["start"] == true {
                servers.ensure_connected();
                if let Some(copies) = state.daemon.copies() {
                    copies.kick();
                }
            }
            HttpResp::json(200, "OK", &servers.sign_ins())
        }
        ("GET", ["v1", "senses"]) => HttpResp::json(
            200,
            "OK",
            &state.daemon.senses_snapshot(state.sense_host.as_ref()),
        ),
        ("POST", ["v1", "senses", id, verb @ ("probe" | "repair")]) => {
            let host = state
                .sense_host
                .clone()
                .or_else(|| state.daemon.sense_host());
            let method = format!("sense.{verb}");
            let answer = host.map_or(Ok((None, false)), |h| {
                h.ask_if_it_can(&percent_decode(id), &method)
            });
            HttpResp::json(
                200,
                "OK",
                &match answer {
                    Ok((says, false)) => json!({"ok": true, "says": says}),
                    Ok((says, true)) => json!({"ok": true, "says": says, "has_none": true}),
                    Err(error) => json!({"ok": false, "error": error}),
                },
            )
        }
        ("POST", ["v1", "senses", id, "restart"]) => {
            let answer = state.daemon.start_restarting_sense(&percent_decode(id));
            HttpResp::json(
                200,
                "OK",
                &match answer {
                    Ok(()) => json!({"ok": true}),
                    Err(error) => json!({"ok": false, "error": error}),
                },
            )
        }
        ("POST", ["v1", "senses", id, "send"]) => {
            let sense_id = percent_decode(id);
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(conversation_id) = body
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return HttpResp::err(
                    400,
                    "Bad Request",
                    "missing_conversation_id",
                    "`conversation_id` (non-empty string) is required",
                );
            };
            let Some(text) = body
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return HttpResp::err(
                    400,
                    "Bad Request",
                    "missing_text",
                    "`text` (non-empty string) is required",
                );
            };
            let idempotency_key = body
                .get("idempotency_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "api:{sense_id}:{}-{}",
                        state.daemon.clock().now_ms(),
                        random_hex(&OsRng, 8)
                    )
                });
            let Some(host) = state
                .sense_host
                .clone()
                .or_else(|| state.daemon.sense_host())
            else {
                return HttpResp::err(
                    503,
                    "Service Unavailable",
                    "sense_host_unavailable",
                    "no sense host is active on this daemon",
                );
            };
            let input = json!({
                "sense": sense_id,
                "conversation_id": conversation_id,
                "text": text,
            });
            let here = host.is_connected(&sense_id);
            let copies = state.daemon.copies();
            if let Some(copies) =
                copies.filter(|c| c.carries(here, "api", &idempotency_key, &input))
            {
                return match copies.send_through_another(
                    crate::heart::copies::For::SendMessage,
                    "api",
                    Trust::Family,
                    &idempotency_key,
                    &input,
                    &[],
                    &CancelToken::new(),
                ) {
                    Ok(receipt) => {
                        let mut receipt: Value =
                            serde_json::from_str(&receipt).unwrap_or_else(|_| json!({}));
                        receipt["ok"] = json!(true);
                        receipt["idempotency_key"] = json!(idempotency_key);
                        HttpResp::json(200, "OK", &receipt)
                    }
                    Err(e) if e.why.contains("paused") => {
                        HttpResp::err(409, "Conflict", "sense_paused", &e.why)
                    }
                    Err(e)
                        if e.never_sent && !e.why.contains(crate::heart::copies::FOR_ANOTHER) =>
                    {
                        HttpResp::err(503, "Service Unavailable", "sense_disconnected", &e.why)
                    }
                    Err(e) => HttpResp::err(502, "Bad Gateway", "outbound_failed", &e.why),
                };
            }
            let recorder = state.daemon.outbound_recorder("the Control API");
            let delivery = if sense_id == "a2a" {
                host.send_peer_message(conversation_id, None, text, &idempotency_key, None)
                    .and_then(|delivery| {
                        recorder.record_peer(&host, delivery, text, &idempotency_key, None)
                    })
            } else {
                recorder
                    .send(
                        &host,
                        &sense_id,
                        conversation_id,
                        text,
                        &idempotency_key,
                        None,
                    )
                    .map(Delivery::Sent)
            };
            match delivery {
                Ok(Delivery::Retrying(mut pending)) => {
                    pending["ok"] = json!(true);
                    pending["sense"] = json!(sense_id);
                    pending["conversation_id"] = json!(conversation_id);
                    pending["idempotency_key"] = json!(idempotency_key);
                    HttpResp::json(202, "Accepted", &pending)
                }
                Ok(Delivery::Sent(sent)) => {
                    if let SessionRecord::Failed(error) = &sent.record {
                        state.daemon.telemetry_sink().emit(
                            TelemetryEvent::new(
                                "control_api",
                                "outbound_record_failed",
                                Level::Warn,
                                state.daemon.clock().now_ms(),
                            )
                            .attr("sense_id", sense_id.as_str())
                            .attr("error", error.as_str()),
                        );
                    }
                    let mut payload = sent.receipt(&sense_id, conversation_id);
                    payload["ok"] = json!(true);
                    payload["idempotency_key"] = json!(idempotency_key);
                    state.events.publish(
                        "sense_outbound",
                        payload.clone(),
                        state.daemon.clock().now_ms(),
                    );
                    HttpResp::json(200, "OK", &payload)
                }
                Err(msg) => {
                    if msg.contains("paused") {
                        HttpResp::err(409, "Conflict", "sense_paused", &msg)
                    } else if msg.contains("not connected") {
                        HttpResp::err(503, "Service Unavailable", "sense_disconnected", &msg)
                    } else {
                        HttpResp::err(502, "Bad Gateway", "outbound_failed", &msg)
                    }
                }
            }
        }
        ("GET", ["v1", "approvals"]) => match state.daemon.approvals_snapshot() {
            Ok(data) => HttpResp::json(200, "OK", &data),
            Err(e) => HttpResp::err(500, "Internal Server Error", e.code(), &e.to_string()),
        },
        ("POST", ["v1", "approvals", id, "decide"]) => {
            let checkpoint_id = percent_decode(id);
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(digest) = body
                .get("digest")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return HttpResp::err(
                    400,
                    "Bad Request",
                    "missing_digest",
                    "`digest` is required to decide a digest-bound approval",
                );
            };
            let approved = match body.get("approved").and_then(Value::as_bool) {
                Some(b) => b,
                None => match body.get("decision").and_then(Value::as_str) {
                    Some("approve") => true,
                    Some("deny") => false,
                    _ => {
                        return HttpResp::err(
                            400,
                            "Bad Request",
                            "missing_approved",
                            "`approved` (boolean) or `decision` (`approve`|`deny`) is required",
                        );
                    }
                },
            };
            let named = body.get("trust").and_then(Value::as_str);
            let trust = match parse_trust_opt(named, Trust::Family) {
                Ok(t) => t,
                Err(r) => return r,
            };
            let lane = match parse_lane_opt(
                body.get("lane").and_then(Value::as_str),
                state.default_lane,
            ) {
                Ok(l) => l,
                Err(r) => return r,
            };
            let session_override = body
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_string);
            let answer = ApprovalAnswer {
                checkpoint_id: checkpoint_id.clone(),
                digest: digest.to_string(),
                approved,
                actor_trust: trust,
            };
            let key = body.get("inbound_key").and_then(Value::as_str);
            let session = session_override.as_deref();
            let ran = decide_listed(state, client, &answer, session, key, lane);
            match ran {
                Ok(report) => {
                    let payload = report.to_json();
                    state.events.publish(
                        "approval_decided",
                        json!({"checkpoint_id": checkpoint_id, "approved": approved, "result": payload}),
                        state.daemon.clock().now_ms(),
                    );
                    HttpResp::json(200, "OK", &payload)
                }
                Err(e) => HttpResp::err(409, "Conflict", e.code(), &e.to_string()),
            }
        }
        ("POST", ["v1", "actions", name]) => {
            let action = percent_decode(name);
            let body = match parse_json_body(&req.body) {
                Ok(b) => b,
                Err(r) => return r,
            };
            if action == "shutdown" {
                if body["replaced"] == true {
                    state.daemon.is_replaced();
                }
                let s = Arc::clone(state);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(25));
                    s.request_shutdown();
                });
                return HttpResp::json(
                    200,
                    "OK",
                    &json!({
                        "ok": true,
                        "action": "shutdown",
                        "outcome": {
                            "ax": "outcome/1",
                            "action": "shutdown",
                            "effect": "private",
                            "audience": {"only": true, "who": "only you"},
                            "target": {"kind": "daemon", "id": state.daemon.bundle().agent.name},
                            "state": "done",
                            "summary": "Daemon shutting down and flushing snapshots.",
                            "postcondition": {"checked": false, "holds": null, "how": "shutdown scheduled"},
                            "receipt": null,
                            "next": [{"command": "ouro-v2 up --json", "why": "start the daemon again"}],
                        }
                    }),
                );
            }
            if action == "reload_credential" {
                let Some(provider) = body.get("provider").and_then(Value::as_str) else {
                    return HttpResp::err(
                        400,
                        "Bad Request",
                        "invalid_input",
                        "`provider` names the provider whose credential changed",
                    );
                };
                let lanes = state.daemon.reload_credential(provider);
                return HttpResp::json(
                    200,
                    "OK",
                    &json!({"ok": true, "action": action, "provider": provider, "lanes": lanes}),
                );
            }
            if action == "test_second_sign_in" {
                let tested = state.daemon.test_second_sign_in();
                return HttpResp::json(200, "OK", &json!({"action": action, "tested": tested}));
            }
            // Elsewhere nothing would end a daemon that was asked and then left running.
            if action == "let_go" && cfg!(unix) {
                let ms = |name: &str| body[name].as_u64().map(Duration::from_millis);
                let within = ms("within_ms").unwrap_or_default();
                let ends_in = ms("ends_in_ms").unwrap_or(LEFT_OVER_AFTER);
                return HttpResp::json(200, "OK", &let_go(state, within, ends_in));
            }
            if action == "restart" {
                if body["update"] == true
                    && let Err(error) = state
                        .daemon
                        .arc_store()
                        .and_then(|arc| Ok(arc.note_update_cuts_turns()?))
                {
                    // Then this restart counts against its turns like any other.
                    state.daemon.telemetry_sink().emit(
                        TelemetryEvent::new(
                            "control_api",
                            "update_not_noted_on_turns",
                            Level::Warn,
                            state.daemon.clock().now_ms(),
                        )
                        .attr("error", error.to_string()),
                    );
                }
                let bundle = state.daemon.bundle();
                return restart_reply(launchd::submit_restart(
                    &launchd::system,
                    &launchd::agents_dir(),
                    &bundle.agent.name,
                    bundle.root(),
                    state.started_at_ms,
                ));
            }
            #[cfg(windows)]
            let executed = state.daemon.execute_action_with_decider(
                &action,
                &body,
                state.sense_host.as_ref(),
                &state.lanes,
                state.default_lane,
                |answer, session| {
                    decide_listed(state, client, answer, session, None, state.default_lane)
                },
            );
            #[cfg(not(windows))]
            let executed = state.daemon.execute_action_with_lanes(
                &action,
                &body,
                state.sense_host.as_ref(),
                &state.lanes,
                state.default_lane,
            );
            match executed {
                Ok(res) => {
                    state.events.publish(
                        "action_executed",
                        json!({"action": action, "state": res["outcome"]["state"]}),
                        state.daemon.clock().now_ms(),
                    );
                    if action == "pause" || action == "resume" {
                        state.events.publish(
                            "pause_changed",
                            json!({"paused": action == "pause"}),
                            state.daemon.clock().now_ms(),
                        );
                    } else if action == "set_sense_paused" {
                        state.events.publish(
                            "pause_changed",
                            json!({
                                "senseId": body.get("senseId"),
                                "paused": res.get("paused").and_then(Value::as_bool).unwrap_or(false),
                            }),
                            state.daemon.clock().now_ms(),
                        );
                    }
                    HttpResp::json(200, "OK", &res)
                }
                Err(e) => {
                    let status = match e {
                        DaemonError::UnknownAction(_) => 404,
                        DaemonError::InvalidActionInput(_)
                        | DaemonError::InvalidCredential { .. } => 400,
                        _ => 409,
                    };
                    let reason = match status {
                        404 => "Not Found",
                        400 => "Bad Request",
                        _ => "Conflict",
                    };
                    HttpResp::err(status, reason, e.code(), &e.to_string())
                }
            }
        }
        ("GET", ["v1", "composed-ui", view]) => {
            let view_name = percent_decode(view);
            match state
                .daemon
                .composed_ui_view(&view_name, state.sense_host.as_ref())
            {
                Ok(tree) => HttpResp::json(200, "OK", &tree),
                Err(msg) => HttpResp::err(404, "Not Found", "unknown_view", &msg),
            }
        }
        _ => HttpResp::err(
            404,
            "Not Found",
            "not_found",
            &format!("no route for {} {}", req.method, req.path),
        ),
    }
}

/// 30 s: hot swap 2026-12-31, far longer than `launchctl bootout` takes to come after the answer,
/// and as long as an agent should go without taking work when the restart that asked has died; a
/// guess.
const LEFT_OVER_AFTER: Duration = Duration::from_secs(30);

/// `POST /v1/actions/let_go`, which `ouro-v2 restart` calls just before it stops this daemon: every
/// turn leaves at the end of the step it is in, saved, and the next daemon goes on with it. Answers
/// once none runs or `within` is over, with how many ran and how many are still in a step, which
/// the stop then cuts off. It can't be taken back, so a daemon nobody stops within `ends_in` of the
/// answer ends by itself ([`ControlServer::is_left_over`]).
fn let_go(state: &ServerState, within: Duration, ends_in: Duration) -> Value {
    let asked = Instant::now();
    let unsettled = || state.daemon.turns_unsettled(state.sense_host.as_ref());
    // A command that runs apart goes on, and the next daemon waits for it.
    let running = || unsettled().saturating_sub(state.daemon.turns_waiting_apart());
    let before = unsettled();
    // Before anything is let go, so that whatever happens below this daemon ends. A restart that
    // asks again gets its whole time.
    let ends_after = |time: Duration| *lock(&state.ends_at) = Instant::now().checked_add(time);
    ends_after(within.saturating_add(ends_in));
    // What falls due now is the next daemon's.
    if let Some(scheduler) = &*lock(&state.scheduler) {
        scheduler.ask_to_stop();
    }
    state.daemon.let_turns_go();
    // One may have started in between.
    let ran = before.max(running());
    let still = loop {
        let still = running();
        if still == 0 || asked.elapsed() >= within {
            break still;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    ends_after(ends_in);
    let waited_ms = u64::try_from(asked.elapsed().as_millis()).unwrap_or(u64::MAX);
    state.daemon.telemetry_sink().emit(
        TelemetryEvent::new(
            "control_api",
            "turns_let_go",
            Level::Info,
            state.daemon.clock().now_ms(),
        )
        .attr("ran", ran)
        .attr("still", still)
        .attr("waited_ms", waited_ms),
    );
    json!({"ok": true, "action": "let_go", "ran": ran, "still": still, "waited_ms": waited_ms})
}

/// What `POST /v1/actions/restart` answers: whether the job that restarts this daemon started.
fn restart_reply(submitted: std::result::Result<(), String>) -> HttpResp {
    match submitted {
        Ok(()) => HttpResp::json(200, "OK", &json!({"ok": true, "action": "restart"})),
        Err(e) => HttpResp::err(409, "Conflict", "restart_unavailable", &e),
    }
}

// ---- Streamed turns, and stopping a turn ---------------------------------------------------------

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The turn a request body asks for: `message` (or `text`), and optional `lane`, `trust`,
/// `inbound_key`, and who it came from and how: `transport` (such as `mcp`; `cli` when absent),
/// `friend_id` and `sender_name`. `claimed_name` and `caller_why` are unverified text only.
/// `boot_id` is for a caller that gives the message to somebody else when this machine goes down:
/// the system's own id of the start the message is for, the same one each time it is sent. Once the
/// machine has started again, the turn answers `cancelled` instead of starting or going on.
/// `POST /v1/conversations/{id}/messages` and `POST /v1/turns/stream` share it.
fn turn_request(
    state: &ServerState,
    session: &str,
    body: &Value,
) -> std::result::Result<TurnRequest, HttpResp> {
    let Some(message) = body
        .get("message")
        .or_else(|| body.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(HttpResp::err(
            400,
            "Bad Request",
            "missing_message",
            "`message` or `text` (non-empty string) is required",
        ));
    };
    let lane = parse_lane_opt(body.get("lane").and_then(Value::as_str), state.default_lane)?;
    let supplied = body.get("trust").and_then(Value::as_str);
    let trust = parse_trust_opt(supplied, Trust::Friend)?;
    let source = body.get("trust_source").and_then(Value::as_str);
    let mut turn_req = TurnRequest::new(session, message);
    turn_req.lane = lane;
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    // Named here, so a turn stopped before it starts still has a journal to say why.
    turn_req.inbound_key = text("inbound_key").or_else(|| {
        let id = ouro_core::random_hex(&ouro_core::OsRng, 6);
        Some(format!("cli:{}:{id}", crate::sanitize(&turn_req.session)))
    });
    turn_req.boot_id = text("boot_id");
    turn_req.transport = text("transport");
    turn_req.friend_id = text("friend_id");
    turn_req.sender_name = text("sender_name");
    // This Mac's own callers name neither a friend nor a trust; older ones say `default` instead.
    let unnamed = (supplied.is_none_or(str::is_empty) || source == Some("default"))
        && matches!(crate::turn_sense(&turn_req), "cli" | "mcp");
    turn_req.trust = match (&turn_req.friend_id, trust) {
        (Some(_), _) => effective_trust(trust, Trust::Family),
        (None, Trust::Friend) if unnamed => Trust::Own,
        (None, _) => trust,
    };
    if crate::turn_sense(&turn_req) == "cli" {
        state.daemon.set_caller_claims(
            &mut turn_req,
            body.get("claimed_name").and_then(Value::as_str),
            body.get("caller_why").and_then(Value::as_str),
        );
    }
    // Old clients always sent a level, even when their user omitted --trust.
    turn_req.trust_source = match (supplied, source) {
        (None | Some(""), _) => Some(TrustSource::Default),
        (_, Some("caller")) => Some(TrustSource::Caller),
        (_, Some("default")) if trust == Trust::Friend => Some(TrustSource::Default),
        (_, Some("known_sender")) if matches_mcp_binding(state, &turn_req) => {
            Some(TrustSource::KnownSender)
        }
        _ => None,
    };
    Ok(turn_req)
}

fn matches_mcp_binding(state: &ServerState, req: &TurnRequest) -> bool {
    use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
    let (Some("mcp"), Some(id)) = (req.transport.as_deref(), req.friend_id.as_deref()) else {
        return false;
    };
    let records = BundleFriends::new(state.daemon.bundle().root()).records();
    let mut found = records.iter().filter(|record| record.id == id);
    found.next().is_some_and(|record| {
        !record.revoked()
            && req.trust == record.trust_level
            && req.sender_name.as_deref() == Some(record.name.as_str())
            && found.next().is_none()
    })
}

/// The rest of the turn can be stopped even while it waits for foreground exit.
fn decide_listed(
    state: &ServerState,
    client: &Arc<TcpStream>,
    answer: &ApprovalAnswer,
    session_override: Option<&str>,
    key: Option<&str>,
    lane: LaneName,
) -> crate::Result<TurnReport> {
    let session = state
        .daemon
        .resolve_approval_session(answer, session_override)?;
    let mut req = TurnRequest::new(&session, "");
    req.inbound_key = key.map(str::to_owned);
    let turn = listed(state, &req, client);
    let model = turn_model(&turn, state.lanes.executor(lane), None);
    let ran = state
        .daemon
        .resume_approval(answer, &session, key, lane, model, |_mailbox| {
            #[cfg(windows)]
            turn.watch_admission(_mailbox.cancel_token());
        });
    turn.ended(&state.daemon, completed(&ran));
    ran
}

/// Lists the turn `req` asks for, whose reply `client` waits for, so it can be stopped.
fn listed<'s>(state: &'s ServerState, req: &TurnRequest, client: &Arc<TcpStream>) -> ApiTurn<'s> {
    state.turns.register(
        &state.daemon.canonical_session(&req.session),
        req.inbound_key.clone(),
        req.transport.as_deref(),
        Some(Arc::clone(client)),
        state.daemon.clock().now_ms(),
    )
}

/// `inner`, made stoppable through `turn`'s listing; `narration` tells a streamed turn's tool
/// calls.
fn turn_model(
    turn: &ApiTurn<'_>,
    inner: Arc<dyn ModelExecutor>,
    narration: Option<Arc<Narration>>,
) -> Arc<dyn ModelExecutor> {
    Arc::new(TurnModel {
        inner,
        turn: turn.handle(),
        narration,
    })
}

fn completed(ran: &crate::Result<TurnReport>) -> bool {
    ran.as_ref()
        .is_ok_and(|report| matches!(report.status.as_str(), "completed" | "refused"))
}

/// A finished turn's reply: its report, with the `id` it ran under, `role` and `session`,
/// published on `WS /v1/events` as `turn_completed`, or `approval_required` when it paused.
fn finished_turn(state: &ServerState, report: &TurnReport, session: &str) -> Value {
    let event_name = if report.approval.is_some() {
        "approval_required"
    } else {
        "turn_completed"
    };
    let mut payload = report.to_json();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("id".into(), json!(report.inbound_key));
        obj.insert("role".into(), json!("assistant"));
        obj.insert("session".into(), json!(session));
    }
    state
        .events
        .publish(event_name, payload.clone(), state.daemon.clock().now_ms());
    payload
}

/// Goes on with the turns the previous daemon was cut off in, each conversation's in order. A
/// caller that sends one again meanwhile hears it is in progress.
fn resume_turns(state: &Arc<ServerState>, turns: Vec<TurnRequest>) {
    let mut by_session: BTreeMap<String, Vec<TurnRequest>> = BTreeMap::new();
    for turn in turns {
        by_session
            .entry(turn.session.clone())
            .or_default()
            .push(turn);
    }
    for mut turns in by_session.into_values() {
        let state = Arc::clone(state);
        std::thread::spawn(move || {
            while !turns.is_empty() {
                let req = turns.remove(0);
                // When they can't be read together, each runs by itself.
                let read = state.daemon.read_together(&req, &turns).unwrap_or_default();
                turns.retain(|t| !t.inbound_key.as_ref().is_some_and(|key| read.contains(key)));
                let model = state.lanes.executor(req.lane);
                match state.daemon.run_turn_arc(&req, model) {
                    Ok(report)
                        if report.status == "in_progress" && state.stop.load(Ordering::SeqCst) =>
                    {
                        return;
                    }
                    Ok(report) => {
                        finished_turn(&state, &report, &req.session);
                    }
                    // A failure is saved with the turn, where `doctor` reads it.
                    Err(error) => {
                        let _ = state.daemon.unheard_turn_failed(&req, &error);
                    }
                }
            }
        });
    }
}

/// How often the turns whose process may still live are looked at again.
const RECHECK_TURNS: Duration = Duration::from_secs(60);

fn resume_subagents(daemon: &Daemon) {
    if let Err(error) = daemon.resume_subagents() {
        let now = daemon.clock().now_ms();
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("subagents", "subagents_not_resumed", Level::Warn, now)
                .attr("error", error.to_string()),
        );
    }
}

/// Goes on with each turn and sub-agent that was in doubt at start once the process that ran it is gone for
/// certain, looking every `pause` until none is left or the server stops.
fn recheck_turns(state: &Weak<ServerState>, pause: Duration) {
    let still = || {
        let state = state.upgrade()?;
        let left = || state.daemon.has_turns_in_doubt() || state.daemon.has_subagents_left();
        let watch = !state.stop.load(Ordering::SeqCst) && left();
        watch.then_some(state)
    };
    while still().is_some() {
        std::thread::sleep(pause);
        let Some(state) = still() else { return };
        resume_subagents(&state.daemon);
        // A look that fails leaves them in doubt, so the next one finds them.
        resume_turns(&state, state.daemon.interrupted_turns().unwrap_or_default());
    }
}

/// A failed turn as an `error` event carries it. `code` is `cancelled` when the turn was
/// stopped in the middle of a step, as `POST /v1/turns/{session}/cancel` does.
fn turn_error(e: &DaemonError) -> Value {
    let (code, message) = match e {
        DaemonError::Turn(TurnError::Model(ModelError::Cancelled)) => (
            "cancelled",
            "the turn was stopped before it finished".to_string(),
        ),
        other => (other.code(), other.to_string()),
    };
    json!({"ok": false, "error": {"code": code, "message": message}})
}

/// `POST /v1/turns/stream`: runs a turn in `session` and streams it as server-sent events while
/// it runs. `delta` (`{"text"}`) is reply text as the model writes it; `tool_start`
/// (`{"id","name","input"}`) and `tool_end` (`{"id","name","ok"}`, with `error` when the call
/// failed and `took_ms` when it ran alone) are the turn's own tool calls, not its sub-agents'.
/// The last event is `done`, the reply `POST /v1/conversations/{id}/messages` answers, or
/// `error` (`{"ok":false,"error":{"code","message"}}`). A `:` comment line comes when there has
/// been nothing to say for a while. A client that goes away does not stop the turn, and its
/// reply is saved to the session as always; `POST /v1/turns/{session}/cancel` stops it. A client
/// that waits with nobody watching sends `"unattended": true`, so a turn that stands still is
/// stopped as if the client had gone.
fn stream_turn(state: &Arc<ServerState>, req: &HttpReq, stream: Arc<TcpStream>) {
    let asked = parse_json_body(&req.body).and_then(|body| {
        let Some(session) = body
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return Err(HttpResp::err(
                400,
                "Bad Request",
                "missing_session",
                "`session` (non-empty string) is required: the conversation the turn runs in",
            ));
        };
        let unattended = body.get("unattended").and_then(Value::as_bool);
        Ok((
            turn_request(state, session, &body)?,
            unattended == Some(true),
        ))
    });
    let (turn_req, unattended) = match asked {
        Ok(r) => r,
        Err(resp) => {
            let _ = write_http(&stream, &resp);
            return;
        }
    };
    let session = turn_req.session.clone();
    let lane = turn_req.lane;
    // Listed before the stream opens, so a client that sees it open can always stop the turn.
    let turn = listed(state, &turn_req, &stream);
    if unattended {
        turn.unattended();
    }
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
                Connection: close\r\n\r\n";
    // Each event goes out as it is written, not held back to share a packet with the next.
    let _ = stream.set_nodelay(true);
    if (&*stream)
        .write_all(head.as_bytes())
        .and_then(|()| (&*stream).flush())
        .is_err()
    {
        return;
    }
    state.events.publish(
        "turn_started",
        json!({"session": session, "lane": lane.as_str()}),
        state.daemon.clock().now_ms(),
    );
    let (frames, unsent) = mpsc::channel();
    let narration = Narration {
        thread: std::thread::current().id(),
        frames: frames.clone(),
        asked: Mutex::new(Asked::default()),
    };
    let model = turn_model(&turn, state.lanes.executor(lane), Some(Arc::new(narration)));
    let (delivered, ran) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || write_frames(&stream, &unsent));
        let last = LastFrame(Some(frames.clone()));
        let mut on_delta = |text: &str| {
            let _ = frames.send(Frame::event("delta", &json!({"text": text})));
        };
        let ran = state
            .daemon
            .run_turn_arc_streaming(&turn_req, model, &mut on_delta);
        // Off the list before the last event goes out, so a client that has it finds nothing
        // left to stop.
        let gone = turn.ended(&state.daemon, completed(&ran)) && !unattended;
        last.send(match &ran {
            Ok(report) => sse("done", &finished_turn(state, report, &session)),
            Err(e) => sse("error", &turn_error(e)),
        });
        (writer.join().unwrap_or(false) && !gone, ran)
    });
    if let Err(e) = &ran {
        let _ = if delivered {
            state.daemon.heard_turn_failed(&turn_req, e)
        } else {
            state.daemon.unheard_turn_failed(&turn_req, e)
        };
    }
    if !delivered {
        state.daemon.telemetry_sink().emit(
            TelemetryEvent::new(
                "control_api",
                "turn_stream_lost",
                Level::Warn,
                state.daemon.clock().now_ms(),
            )
            .attr("session_id", session.as_str()),
        );
    }
}

/// What a streamed turn's writer sends: an event, or the last one, after which it stops.
enum Frame {
    Event(String),
    End(String),
}

impl Frame {
    fn event(name: &str, data: &Value) -> Self {
        Self::Event(sse(name, data))
    }
}

/// One server-sent event: `event: <name>`, and its JSON on one `data:` line.
fn sse(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// Sends a streamed turn's last frame: the one it is given, or an `error` when the turn ended
/// some other way, so the writer never waits on a turn that is gone.
struct LastFrame(Option<Sender<Frame>>);

impl LastFrame {
    fn send(mut self, text: String) {
        if let Some(frames) = self.0.take() {
            let _ = frames.send(Frame::End(text));
        }
    }
}

impl Drop for LastFrame {
    fn drop(&mut self) {
        if let Some(frames) = self.0.take() {
            let gone = json!({"ok": false, "error": {
                "code": "turn_failed",
                "message": "the turn stopped unexpectedly",
            }});
            let _ = frames.send(Frame::End(sse("error", &gone)));
        }
    }
}

/// Writes a streamed turn's frames as they come, and a comment when there has been nothing to
/// say for [`STREAM_HEARTBEAT`], until the last frame. `false` when the client did not get them
/// all.
fn write_frames(mut stream: &TcpStream, frames: &Receiver<Frame>) -> bool {
    loop {
        let (text, last) = match frames.recv_timeout(STREAM_HEARTBEAT) {
            Ok(Frame::Event(text)) => (text, false),
            Ok(Frame::End(text)) => (text, true),
            Err(RecvTimeoutError::Timeout) => (": still working\n\n".to_string(), false),
            Err(RecvTimeoutError::Disconnected) => return false,
        };
        if stream
            .write_all(text.as_bytes())
            .and_then(|()| stream.flush())
            .is_err()
        {
            return false;
        }
        if last {
            let _ = stream.shutdown(std::net::Shutdown::Write);
            return true;
        }
    }
}

/// What a cancel found.
enum Found {
    /// The turn that has the session stops. Its entry in `active_turns`, unless it had none yet.
    Stopped(Option<ActiveTurn>),
    /// The client took back its own turn, which waited.
    Withdrawn,
    /// The turn has its answer and is handing it over.
    Over,
    Nothing,
}

/// `POST /v1/turns/{session}/cancel`: stops the turn running in `session` (its canonical id) at its
/// current step, whoever started it: the Control API, the daemon itself (a habit, an approval's
/// resumed turn) or a sense. It stops that one turn. The messages that wait behind it stay, and are
/// answered next. With `only`, the key a client sent its own turn under, it stops that turn, and
/// leaves one that somebody else has running.
///
/// Always answers `ok`, with `cancelled` saying whether a turn was stopped and `summary` what
/// happened. When one was, `stopped` is its entry in `active_turns`, to watch it end by, and
/// `waiting` how many messages wait behind it.
fn cancel_turn(state: &ServerState, session: &str, only: Option<&str>) -> Value {
    let now = state.daemon.clock().now_ms();
    let holder = state.daemon.steering.holder(session);
    let active = state.daemon.active_turns(state.sense_host.as_ref());
    let host = state.daemon.steering.host(state.sense_host.as_ref());
    let found = match (only, &holder) {
        (Some(key), holder) if holder.as_ref().and_then(|h| h.key.as_deref()) != Some(key) => {
            match state.turns.stop(session, Which::Sent(key), now) {
                true => {
                    // It may have got the session meanwhile.
                    let now_has = state.daemon.steering.holder(session);
                    if let Some(own) = now_has.filter(|now| now.key.as_deref() == Some(key)) {
                        own.token.cancel();
                    }
                    Found::Withdrawn
                }
                false => Found::Nothing,
            }
        }
        (_, Some(holder)) => match &holder.own {
            Some(transport) => {
                // Register the reason before waking a model that can finish on another thread.
                if let Some(which) = Which::holding(holder) {
                    state.turns.stop(session, which, now);
                }
                holder.token.cancel();
                let listed = |turn: &&ActiveTurn| is_own(turn, session, transport);
                Found::Stopped(active.iter().find(listed).cloned())
            }
            None => {
                let key = holder.key.as_deref();
                let told = host.as_ref().and_then(|host| host.stop_turn(session, key));
                // An editor's turn is on a token of its own, which no host knows.
                holder.token.cancel();
                match told {
                    Some(stop) if !stop.cancelled => Found::Over,
                    told => Found::Stopped(told.map(|stop| stop.turn)),
                }
            }
        },
        // Nothing has the session: what there is waits for a sign-in, or has just answered.
        (_, None) => {
            let chat = active.iter().find(|turn| turn.session_id == session);
            match (chat, state.turns.first(session)) {
                (Some(chat), listed) if listed.is_none_or(|at| chat.started_ms <= at) => {
                    match host.as_ref().and_then(|host| host.stop_turn(session, None)) {
                        Some(stop) if stop.cancelled => Found::Stopped(Some(stop.turn)),
                        Some(_) => Found::Over,
                        None => Found::Nothing,
                    }
                }
                (_, Some(_)) => {
                    state.turns.stop(session, Which::First, now);
                    Found::Stopped(None)
                }
                (_, None) => Found::Nothing,
            }
        }
    };
    let cancelled = matches!(found, Found::Stopped(_) | Found::Withdrawn);
    if cancelled {
        #[cfg(windows)]
        state.daemon.foreground_exits.wake_cancelled();
        state.daemon.telemetry_sink().emit(
            TelemetryEvent::new("control_api", "turn_cancelled", Level::Info, now)
                .attr("session_id", session),
        );
        state
            .events
            .publish("turn_cancelled", json!({"session": session}), now);
    }
    let mut answer = json!({"ok": true, "session": session, "cancelled": cancelled});
    let summary = match found {
        Found::Stopped(turn) => {
            let chats = host.map_or_else(Vec::new, |host| host.active_turns_snapshot());
            let chats = chats.iter().filter(|chat| chat.session_id == session);
            let of_chats: usize = chats
                .map(|chat| {
                    let stopped = turn.as_ref().is_some_and(|turn| same_turn(turn, chat));
                    usize::from(!stopped) + chat.queued_count
                })
                .sum();
            let waiting = of_chats + state.turns.waiting(session, holder.as_ref());
            answer["stopped"] = json!(turn);
            answer["waiting"] = json!(waiting);
            let kept = match waiting {
                0 => String::new(),
                1 => " The message waiting behind it is kept and answered next.".into(),
                n => format!(" The {n} messages waiting behind it are kept and answered next."),
            };
            format!("Stopping the turn in session `{session}`: it ends at its current step.{kept}")
        }
        Found::Withdrawn => format!(
            "Your message waiting for session `{session}` is taken back. Nothing else there was stopped."
        ),
        Found::Over => {
            answer["finished"] = json!(true);
            format!(
                "The turn in session `{session}` has finished and is handing over its answer, so there was nothing to stop."
            )
        }
        Found::Nothing if only.is_some() && holder.is_some() => format!(
            "Your turn in session `{session}` isn't running, so there was nothing to stop. Another turn runs there."
        ),
        Found::Nothing => {
            let others: Vec<String> = active
                .iter()
                .map(|t| format!("`{}`", t.session_id))
                .collect();
            let running = match others.is_empty() {
                true => String::new(),
                false => format!(" Turns are running in {}.", others.join(", ")),
            };
            format!(
                "No turn is running in session `{session}`, so there was nothing to stop.{running}"
            )
        }
    };
    answer["summary"] = json!(summary);
    answer
}

/// Whether `turn` is the entry of the turn the daemon runs itself in `session`.
fn is_own(turn: &ActiveTurn, session: &str, transport: &str) -> bool {
    turn.session_id == session && turn.conversation_id == session && turn.transport == transport
}

fn same_turn(a: &ActiveTurn, b: &ActiveTurn) -> bool {
    (a.started_ms, &a.transport, &a.conversation_id)
        == (b.started_ms, &b.transport, &b.conversation_id)
}

/// Adds the Control API's waiting messages to the count of the turn that each waits behind.
fn count_waiting(state: &ServerState, active: &mut [ActiveTurn]) {
    let sessions: BTreeSet<String> = active.iter().map(|t| t.session_id.clone()).collect();
    for session in sessions {
        let holder = state.daemon.steering.holder(&session);
        let waiting = state.turns.waiting(&session, holder.as_ref());
        let own = holder.as_ref().and_then(|holder| holder.own.as_deref());
        let runs = own
            .and_then(|by| active.iter().position(|t| is_own(t, &session, by)))
            .or_else(|| active.iter().position(|t| t.session_id == session));
        if let Some(at) = runs {
            active[at].queued_count += waiting;
        }
    }
}

/// Where a streamed turn's tool calls are told: only calls from the thread the turn runs on,
/// since its sub-agents run on threads of their own.
struct Narration {
    thread: ThreadId,
    frames: Sender<Frame>,
    asked: Mutex<Asked>,
}

/// The tool calls a streamed turn asked for whose results have not gone back to the model yet.
#[derive(Default)]
struct Asked {
    /// Each call's id and tool name.
    calls: Vec<(String, String)>,
    /// When the last one was asked for.
    at: Option<Instant>,
}

impl Narration {
    /// Tells the tool results `request` carries back to the model.
    fn results(&self, request: &ModelRequest) {
        let mut asked = lock(&self.asked);
        if asked.calls.is_empty() {
            return;
        }
        // A lone call's time is its own; calls run together share theirs, so none is told.
        let took = asked
            .at
            .filter(|_| asked.calls.len() == 1)
            .map(|at| at.elapsed());
        for message in request.messages.iter().rev().take(4) {
            for block in &message.content {
                let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } = block
                else {
                    continue;
                };
                let Some(at) = asked.calls.iter().position(|(id, _)| id == tool_use_id) else {
                    continue;
                };
                let (id, name) = asked.calls.remove(at);
                let mut data = json!({"id": id, "name": name, "ok": !is_error});
                if let Some(took) = took {
                    data["took_ms"] = json!(u64::try_from(took.as_millis()).unwrap_or(u64::MAX));
                }
                if *is_error {
                    let why = ouro_core::outside::unmarked(content);
                    let why = why.lines().map(str::trim).find(|l| !l.is_empty());
                    let why: String = why
                        .unwrap_or_default()
                        .chars()
                        .take(TOOL_ERROR_CHARS)
                        .collect();
                    data["error"] = json!(why);
                }
                let _ = self.frames.send(Frame::event("tool_end", &data));
            }
        }
    }

    /// Tells a tool call as the model asks for it.
    fn asked(&self, id: &str, name: &str, input: &Value) {
        let mut asked = lock(&self.asked);
        asked.calls.push((id.to_string(), name.to_string()));
        asked.at = Some(Instant::now());
        drop(asked);
        let data = json!({"id": id, "name": name, "input": input});
        let _ = self.frames.send(Frame::event("tool_start", &data));
    }
}

/// The model a Control API turn runs on: its [`TurnHandle`] counts its progress and can stop it, and a streamed turn's
/// [`Narration`] tells its tool calls as the model asks for them and as their results go back.
struct TurnModel {
    inner: Arc<dyn ModelExecutor>,
    turn: TurnHandle,
    narration: Option<Arc<Narration>>,
}

impl ModelExecutor for TurnModel {
    fn not_yet(&self) -> Option<NotYet> {
        self.inner.not_yet()
    }

    fn worth_asking(&self) -> bool {
        self.inner.worth_asking()
    }

    fn stopped(&self) -> bool {
        self.turn.stopped()
    }

    fn hand_over(&self, other: Arc<dyn ModelExecutor>) -> Arc<dyn ModelExecutor> {
        Arc::new(Self {
            inner: other,
            turn: self.turn.clone(),
            narration: self.narration.clone(),
        })
    }

    fn identity(&self) -> *const () {
        self.inner.identity()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        if !self.turn.step(cancel) {
            return Err(ModelError::Cancelled);
        }
        let told = self
            .narration
            .as_ref()
            .filter(|n| n.thread == std::thread::current().id())
            .map(Arc::clone);
        if let Some(narration) = &told {
            narration.results(request);
        }
        let stream = self.inner.complete(request, cancel)?;
        Ok(Box::new(TurnModelStream {
            stream,
            cancel: cancel.clone(),
            turn: self.turn.clone(),
            told,
            ended: false,
        }))
    }
}

/// A model stream that ends as soon as its call is cancelled and tells tool calls as the model
/// asks for them.
struct TurnModelStream {
    stream: ModelStream,
    cancel: CancelToken,
    turn: TurnHandle,
    told: Option<Arc<Narration>>,
    ended: bool,
}

impl Iterator for TurnModelStream {
    type Item = std::result::Result<ModelEvent, ModelError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        if self.cancel.is_cancelled() {
            self.ended = true;
            return Some(Err(ModelError::Cancelled));
        }
        let item = self.stream.next();
        self.cancel.beat();
        if let Some(Ok(ModelEvent::Block(ContentBlock::ToolUse { id, name, input }))) = &item {
            self.turn.asked_for(name);
            if let Some(n) = &self.told {
                n.asked(id, name, input);
            }
        }
        item
    }
}

// ---- RFC 6455 WebSocket (`WS /v1/events`) ---------------------------------------------------

fn ws_accept_key(client_key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(client_key.trim().as_bytes());
    sha.update(WS_GUID.as_bytes());
    B64.encode(sha.finalize())
}

fn encode_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(payload);
    frame
}

fn read_ws_frame(reader: &mut BufReader<PolledStream>) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first) {
        Ok(0) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "eof",
            ));
        }
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::WouldBlock
                || e.kind() == std::io::ErrorKind::TimedOut =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    // Once a frame has started, give the rest of the frame a real deadline so a timeout
    // mid-frame closes the connection instead of desyncing the stream.
    let _ = reader
        .get_ref()
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)));
    let res = (|| -> std::io::Result<(u8, Vec<u8>)> {
        let mut second = [0u8; 1];
        reader.read_exact(&mut second)?;
        let opcode = first[0] & 0x0f;
        let masked = (second[0] & 0x80) != 0;
        let mut len = u64::from(second[0] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext)?;
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext);
        }
        if len > MAX_BODY_BYTES as u64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "websocket frame too large",
            ));
        }
        let mask = if masked {
            let mut m = [0u8; 4];
            reader.read_exact(&mut m)?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len as usize];
        reader.read_exact(&mut payload)?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Ok((opcode, payload))
    })();
    let _ = reader
        .get_ref()
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));
    res.map(Some)
}

fn handle_websocket(
    state: &Arc<ServerState>,
    req: &HttpReq,
    mut reader: BufReader<PolledStream>,
    stream: Arc<TcpStream>,
) {
    let Some(key) = req.header("sec-websocket-key") else {
        let _ = write_http(
            &stream,
            &HttpResp::err(
                400,
                "Bad Request",
                "missing_ws_key",
                "Sec-WebSocket-Key header is required",
            ),
        );
        return;
    };
    let accept = ws_accept_key(key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let mut stream = PolledStream::new(stream);
    if stream.write_all(handshake.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }
    let _ = stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(10)));
    let _ = reader
        .get_ref()
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(500)));

    let hello = json!({
        "type": "hello",
        "ts_ms": state.daemon.clock().now_ms(),
        "data": {
            "agent": state.daemon.bundle().agent.name,
            "engine": ENGINE_NAME,
            "paused": state.daemon.is_paused(),
        }
    })
    .to_string();
    let writer = Arc::new(Mutex::new(stream));
    {
        let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
        if w.write_all(&encode_ws_frame(0x1, hello.as_bytes()))
            .is_err()
            || w.flush().is_err()
        {
            return;
        }
    }

    let (sub_id, rx) = state.events.subscribe();
    let closed = Arc::new(AtomicBool::new(false));
    let writer_clone = Arc::clone(&writer);
    let closed_clone = Arc::clone(&closed);
    let stop_clone = Arc::clone(&state.stop);

    let push_thread = std::thread::spawn(move || {
        while !closed_clone.load(Ordering::SeqCst) && !stop_clone.load(Ordering::SeqCst) {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(msg) => {
                    let frame = encode_ws_frame(0x1, msg.as_bytes());
                    let mut w = writer_clone.lock().unwrap_or_else(PoisonError::into_inner);
                    if w.write_all(&frame).is_err() || w.flush().is_err() {
                        closed_clone.store(true, Ordering::SeqCst);
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });

    while !closed.load(Ordering::SeqCst) && !state.stop.load(Ordering::SeqCst) {
        match read_ws_frame(&mut reader) {
            Ok(Some((0x8, _))) => {
                // Close frame
                let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = w.write_all(&encode_ws_frame(0x8, &[]));
                let _ = w.flush();
                break;
            }
            Ok(Some((0x9, payload))) => {
                // Ping -> Pong
                let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                if w.write_all(&encode_ws_frame(0xA, &payload)).is_err() || w.flush().is_err() {
                    break;
                }
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => break,
        }
    }

    closed.store(true, Ordering::SeqCst);
    state.events.unsubscribe(sub_id);
    let _ = push_thread.join();
}

// ---- Loopback ControlClient (used by ouro-cli & tests) --------------------------------------

const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

fn build_control_agent(read_timeout: Option<Duration>) -> control_ureq::Agent {
    control_agent(CONTROL_CONNECT_TIMEOUT, read_timeout, CONTROL_WRITE_TIMEOUT)
}

fn control_agent(
    connect: Duration,
    read: Option<Duration>,
    write: Duration,
) -> control_ureq::Agent {
    control_ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        // ureq 3 reads HTTP_PROXY by default, which would send the daemon's token to the proxy.
        .proxy(None)
        .timeout_connect(Some(connect))
        .timeout_per_read(read)
        .timeout_per_write(Some(write))
        .build()
        .into()
}

#[derive(Debug, Clone)]
pub struct ControlClient {
    base_url: String,
    token: String,
    read_timeout: Duration,
    turn_timeout: Duration,
    agent: control_ureq::Agent,
    turn_agent: control_ureq::Agent,
    backup_agent: control_ureq::Agent,
    #[cfg(windows)]
    daemon: Option<Arc<DaemonDescriptor>>,
}

/// A daemon's rejection is distinct from a backup whose result the caller did not receive.
#[derive(Debug)]
pub enum BackupError {
    Rejected(String),
    Unconfirmed(String),
}

impl ControlClient {
    /// Default read timeout for snappy control/read requests (health, status, listings).
    pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
    /// Default read timeout for long-running turn, message, approval, and action requests.
    pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(300);

    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        let read_timeout = Self::DEFAULT_READ_TIMEOUT;
        let turn_timeout = Self::DEFAULT_TURN_TIMEOUT;
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            read_timeout,
            turn_timeout,
            agent: build_control_agent(Some(read_timeout)),
            turn_agent: build_control_agent(Some(turn_timeout)),
            // A database copy has no turn deadline; connect and write remain bounded.
            backup_agent: build_control_agent(None),
            #[cfg(windows)]
            daemon: None,
        }
    }

    pub fn from_descriptor(desc: &DaemonDescriptor) -> Self {
        let client = Self::new(desc.base_url(), desc.token.clone());
        #[cfg(windows)]
        let client = Self {
            daemon: Some(Arc::new(desc.clone())),
            ..client
        };
        client
    }

    /// Checked before every request ([`Self::url`]): once the daemon has ended, another program
    /// can have its port, and would be sent its token.
    #[cfg(windows)]
    fn refuse_if_ended(&self) -> std::result::Result<(), String> {
        match &self.daemon {
            Some(desc) if desc.windows_process_gone() => {
                // Callers know from these words that nobody is there.
                Err(format!(
                    "Connection refused: the daemon has ended (pid {})",
                    desc.pid
                ))
            }
            _ => Ok(()),
        }
    }

    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self.agent = build_control_agent(Some(timeout));
        self
    }

    /// Gives connecting, each write and each read `limit`, for a request nobody waits on.
    pub fn within(mut self, limit: Duration) -> Self {
        self.read_timeout = limit;
        self.agent = control_agent(limit, Some(limit), limit);
        self
    }

    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = timeout;
        self.turn_agent = build_control_agent(Some(timeout));
        self
    }

    /// Bounds waiting for a backup response without changing any turn or status deadline.
    /// A timeout does not cancel the daemon's backup.
    pub fn with_backup_timeout(mut self, timeout: Duration) -> Self {
        self.backup_agent = build_control_agent(Some(timeout));
        self
    }

    pub fn read_timeout(&self) -> Duration {
        self.read_timeout
    }

    pub fn turn_timeout(&self) -> Duration {
        self.turn_timeout
    }

    /// Where to send a request for `path`. Every request asks here first, so none goes to an
    /// address that isn't the daemon's.
    fn url(&self, path: &str) -> std::result::Result<String, String> {
        #[cfg(windows)]
        self.refuse_if_ended()?;
        let url = format!("{}{path}", self.base_url);
        // ureq 3 sends the request, token included, to port 80 when it can't read the port.
        match url.parse::<control_ureq::http::Uri>() {
            Ok(uri) if uri.port().is_some() => Ok(url),
            _ => Err(format!(
                "`{}` is not a daemon's address: it needs a host and a port",
                self.base_url
            )),
        }
    }

    pub fn get(&self, path: &str) -> std::result::Result<(u16, Value), String> {
        let url = self.url(path)?;
        let resp = self
            .agent
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .call();
        parse_client_resp(resp)
    }

    fn post_with_agent(
        &self,
        agent: &control_ureq::Agent,
        path: &str,
        body: &Value,
    ) -> std::result::Result<(u16, Value), String> {
        let url = self.url(path)?;
        let resp = agent
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(body.to_string());
        parse_client_resp(resp)
    }

    pub fn post(&self, path: &str, body: &Value) -> std::result::Result<(u16, Value), String> {
        self.post_with_agent(&self.agent, path, body)
    }

    pub fn post_turn(&self, path: &str, body: &Value) -> std::result::Result<(u16, Value), String> {
        self.post_with_agent(&self.turn_agent, path, body)
    }

    pub fn health(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/health"))
    }

    /// A stopping daemon still owns the bundle, but won't take new work.
    pub fn is_stopping(&self) -> std::result::Result<bool, String> {
        Ok(self.get_unless_stopping("/v1/health")?.is_none())
    }

    /// Shutdown can begin after the health check. Only an explicit stop is `None`.
    pub fn status_unless_stopping(&self) -> std::result::Result<Option<Value>, String> {
        self.get_unless_stopping("/v1/status")
    }

    fn get_unless_stopping(&self, path: &str) -> std::result::Result<Option<Value>, String> {
        match self.get(path) {
            Ok((503, body)) if body["error"]["code"] == "daemon_stopping" => Ok(None),
            other => expect_200(other).map(Some),
        }
    }

    pub fn status(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/status"))
    }

    pub fn conversations(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/conversations"))
    }

    pub fn conversation(&self, id: &str) -> std::result::Result<Value, String> {
        expect_200(self.get(&format!("/v1/conversations/{}", percent_encode_segment(id))))
    }

    pub fn post_message(&self, id: &str, body: &Value) -> std::result::Result<Value, String> {
        expect_200(self.post_turn(
            &format!("/v1/conversations/{}/messages", percent_encode_segment(id)),
            body,
        ))
    }

    /// Queues `text` as guidance for the turn running in `session`
    /// (`POST /v1/turns/{session}/steer`); `/v1/status` lists the turns running now under
    /// `active_turns`.
    pub fn steer_turn(&self, session: &str, text: &str) -> std::result::Result<Value, String> {
        expect_200(self.post(
            &format!("/v1/turns/{}/steer", percent_encode_segment(session)),
            &json!({"text": text}),
        ))
    }

    /// Runs a turn and streams it as it runs (`POST /v1/turns/stream`). `body` is the
    /// `POST /v1/conversations/{id}/messages` body with `session` added. The events arrive in
    /// order, ending with `done` (the reply) or `error`; [`Self::cancel_turn`] stops the turn.
    /// [`TurnStream::Unsupported`] means the daemon predates streamed turns, so the turn has not
    /// run: send it with [`Self::post_message`].
    pub fn stream_turn(&self, body: &Value) -> std::result::Result<TurnStream, String> {
        let url = self.url("/v1/turns/stream")?;
        let resp = self
            .turn_agent
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .send(body.to_string());
        match resp {
            Ok(r)
                if r.status().is_success() && response_content_type(&r) == "text/event-stream" =>
            {
                Ok(TurnStream::Events(TurnEvents {
                    reader: BufReader::new(Box::new(r.into_body().into_reader())),
                    ended: false,
                }))
            }
            Ok(r) if r.status().is_success() => Err(format!(
                "the daemon answered a streamed turn with `{}`, not an event stream",
                response_content_type(&r)
            )),
            other => match parse_client_resp(other)? {
                (404, val)
                    if val.pointer("/error/code").and_then(Value::as_str) == Some("not_found") =>
                {
                    Ok(TurnStream::Unsupported)
                }
                (status, val) => Err(status_error(status, &val)),
            },
        }
    }

    /// Stops the turn running in `session` (`POST /v1/turns/{session}/cancel`), whoever started it:
    /// it ends at its current step, and the messages waiting behind it are answered next. The
    /// answer's `cancelled` says whether one was running; `summary` says what happened.
    pub fn cancel_turn(&self, session: &str) -> std::result::Result<Value, String> {
        expect_200(self.post(
            &format!("/v1/turns/{}/cancel", percent_encode_segment(session)),
            &json!({}),
        ))
    }

    /// Backs up the live database while the daemon keeps running (`POST /v1/backup`): a
    /// verified copy at `state/backups/ouro-<UTC time>.db`, keeping the newest `keep` backups
    /// (default 7, at most 100). Returns the receipt: `path`, `bytes`, `sha256`, `integrity_ok`,
    /// `created_at_ms`, `keep`, `pruned` and a one-line `summary`.
    /// Waits for the real receipt, independently of the turn timeout. If the connection
    /// breaks, the backup may still finish: list and verify existing backups, rather than
    /// requesting another one.
    pub fn backup(&self, keep: Option<usize>) -> std::result::Result<Value, BackupError> {
        let body = keep.map_or_else(|| json!({}), |keep| json!({"keep": keep}));
        let url = self.url("/v1/backup").map_err(BackupError::Unconfirmed)?;
        let response = self
            .backup_agent
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|error| BackupError::Unconfirmed(client_error(error)))?;
        let status = response.status().as_u16();
        let confirmed = response.status().is_success();
        let (_, value) = parse_client_resp(Ok(response)).map_err(|problem| {
            if confirmed {
                BackupError::Unconfirmed(problem)
            } else {
                BackupError::Rejected(problem)
            }
        })?;
        if confirmed {
            Ok(value)
        } else {
            Err(BackupError::Rejected(status_error(status, &value)))
        }
    }

    /// Counts one use of an agent-facing surface in the daemon's usage ledger.
    pub fn record_use(
        &self,
        kind: &str,
        surface: &str,
        ok: bool,
        session: &str,
    ) -> std::result::Result<Value, String> {
        expect_200(self.post(
            "/v1/usage",
            &json!({"kind": kind, "surface": surface, "ok": ok, "session": session}),
        ))
    }

    pub fn obligations(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/obligations"))
    }

    pub fn senses(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/senses"))
    }

    /// Which MCP servers are signed in, for `doctor --probe`: [`McpClientTools::sign_ins`].
    ///
    /// [`McpClientTools::sign_ins`]: crate::hands::mcp_client::McpClientTools::sign_ins
    pub fn mcp_sign_ins(&self) -> std::result::Result<Value, String> {
        // A server that has just stopped is started again first.
        expect_200(self.post_turn("/v1/mcp/sign-ins", &json!({})))
    }

    /// Starts the MCP servers that no turn has started yet, for `doctor --moved`, and waits for
    /// them. A daemon from before this starts none.
    pub fn start_mcp_servers(&self) -> std::result::Result<(), String> {
        expect_200(self.post_turn("/v1/mcp/sign-ins", &json!({"start": true}))).map(|_| ())
    }

    /// The sense's live round trip (`verb` "probe", for `doctor --probe`) or its own repair
    /// ("repair", for `doctor --fix`), or a "restart" of its process, answered once under way: `{ok, says}` (`says` null when it has no live test, which `has_none` then says, when it couldn't be asked or when it repaired nothing) or
    /// `{ok: false, error}`.
    pub fn ask_sense(&self, sense_id: &str, verb: &str) -> std::result::Result<Value, String> {
        expect_200(self.post(
            &format!("/v1/senses/{}/{verb}", percent_encode_segment(sense_id)),
            &json!({}),
        ))
    }

    pub fn send_sense_message(
        &self,
        sense_id: &str,
        body: &Value,
    ) -> std::result::Result<Value, String> {
        // Another machine may have to send it.
        expect_200(self.post_turn(
            &format!("/v1/senses/{}/send", percent_encode_segment(sense_id)),
            body,
        ))
    }

    pub fn approvals(&self) -> std::result::Result<Value, String> {
        expect_200(self.get("/v1/approvals"))
    }

    pub fn decide_approval(&self, id: &str, body: &Value) -> std::result::Result<Value, String> {
        expect_200(self.post_turn(
            &format!("/v1/approvals/{}/decide", percent_encode_segment(id)),
            body,
        ))
    }

    pub fn action(&self, name: &str, body: &Value) -> std::result::Result<Value, String> {
        // A frozen daemon may not read this until another command has saved the opposite choice.
        let mut stamped;
        let body = if matches!(name, "pause" | "resume")
            && body.is_object()
            && body.get("requested_at_ms").is_none()
        {
            stamped = body.clone();
            stamped["requested_at_ms"] = json!(ouro_core::Clock::now_ms(&ouro_core::SystemClock));
            &stamped
        } else {
            body
        };
        expect_200(self.post_turn(
            &format!("/v1/actions/{}", percent_encode_segment(name)),
            body,
        ))
    }

    /// Tells the daemon that `provider`'s stored credential changed ([`Daemon::reload_credential`]).
    pub fn reload_credential(&self, provider: &str) -> std::result::Result<Value, String> {
        expect_200(self.post(
            "/v1/actions/reload_credential",
            &json!({"provider": provider}),
        ))
    }

    pub fn composed_ui(&self, view: &str) -> std::result::Result<Value, String> {
        expect_200(self.get(&format!("/v1/composed-ui/{}", percent_encode_segment(view))))
    }

    pub fn shutdown(&self) -> std::result::Result<Value, String> {
        expect_200(self.post("/v1/actions/shutdown", &json!({})))
    }

    /// [`Self::shutdown`] for a daemon that another one replaces at once: it leaves the commands of
    /// its turns running, and the next one waits for them.
    pub fn shutdown_for_another(&self) -> std::result::Result<Value, String> {
        expect_200(self.post("/v1/actions/shutdown", &json!({"replaced": true})))
    }

    /// Has the daemon's turns finish the step they are in, for at most `within`, before the caller
    /// stops it: `{ran, still, waited_ms}`, with `still` the turns in a step it didn't wait out. A
    /// daemon asked this takes no work any more and ends by itself if nobody stops it.
    pub fn let_go(&self, within: Duration) -> std::result::Result<Value, String> {
        let within_ms = u64::try_from(within.as_millis()).unwrap_or(u64::MAX);
        let patient = self
            .clone()
            .with_read_timeout(within + Self::DEFAULT_READ_TIMEOUT);
        expect_200(patient.post("/v1/actions/let_go", &json!({"within_ms": within_ms})))
    }
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn response_content_type(response: &control_ureq::http::Response<control_ureq::Body>) -> &str {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or("text/plain")
}

/// The error in the words callers look for: a frozen daemon "timed out", and with "Connection
/// Failed" no daemon got the request.
fn client_error(error: control_ureq::Error) -> String {
    use control_ureq::{Error, Timeout};
    use std::io::ErrorKind as Kind;
    match error {
        Error::Timeout(Timeout::Connect) => "Connection Failed: timed out".into(),
        Error::Timeout(which) => format!("timed out ({which})"),
        // On this machine these come only from connecting.
        Error::Io(e)
            if matches!(
                e.kind(),
                Kind::ConnectionRefused
                    | Kind::AddrNotAvailable
                    | Kind::HostUnreachable
                    | Kind::NetworkUnreachable
                    | Kind::PermissionDenied
            ) =>
        {
            format!("Connection Failed: {e}")
        }
        other => other.to_string(),
    }
}

fn parse_client_resp(
    resp: std::result::Result<
        control_ureq::http::Response<control_ureq::Body>,
        control_ureq::Error,
    >,
) -> std::result::Result<(u16, Value), String> {
    let response = resp.map_err(client_error)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| {
            let why = client_error(e.into());
            let problem = format!("could not read the daemon's reply: {why}");
            // Callers distinguish a refusal from a lost answer by the HTTP prefix.
            if (200..300).contains(&status) {
                problem
            } else {
                format!("HTTP {status}: {problem}")
            }
        })?;
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok((status, value)),
        // A cut-off or empty reply says nothing about what the daemon did, so it's no success.
        Err(e) if (200..300).contains(&status) => {
            Err(format!("could not read the daemon's reply: {e}"))
        }
        Err(_) => Ok((status, Value::Null)),
    }
}

fn expect_200(
    res: std::result::Result<(u16, Value), String>,
) -> std::result::Result<Value, String> {
    let (status, val) = res?;
    if (200..300).contains(&status) {
        Ok(val)
    } else {
        Err(status_error(status, &val))
    }
}

/// What a daemon that is stopping says to everything it is asked.
const STOPPING: &str = "the daemon is stopping; wait for it to finish before trying again";

/// Whether `error`, from a [`ControlClient`] call, is a stopping daemon's refusal. It did nothing
/// with the request, so asking again is safe.
pub fn refused_while_stopping(error: &str) -> bool {
    error.starts_with("HTTP 503: ") && error.ends_with(STOPPING)
}

fn status_error(status: u16, val: &Value) -> String {
    let msg = val
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("request failed");
    format!("HTTP {status}: {msg}")
}

/// What `POST /v1/turns/stream` answered ([`ControlClient::stream_turn`]).
#[derive(Debug)]
pub enum TurnStream {
    /// The turn runs; its events arrive as it does.
    Events(TurnEvents),
    /// The daemon predates streamed turns, and the turn did not run.
    Unsupported,
}

/// One event of a streamed turn: `delta`, `tool_start`, `tool_end`, then `done` or `error`,
/// with its JSON data.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnStreamEvent {
    pub event: String,
    pub data: Value,
}

/// A streamed turn's events in order. It ends after `done` or `error`; a stream that breaks
/// before either ends with an `Err` saying so.
pub struct TurnEvents {
    reader: BufReader<Box<dyn Read + Send + Sync + 'static>>,
    ended: bool,
}

impl std::fmt::Debug for TurnEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnEvents")
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl TurnEvents {
    fn broke(&mut self, why: String) -> Option<std::result::Result<TurnStreamEvent, String>> {
        self.ended = true;
        Some(Err(why))
    }
}

impl Iterator for TurnEvents {
    type Item = std::result::Result<TurnStreamEvent, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        let (mut event, mut data) = (String::new(), String::new());
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    return self
                        .broke("the daemon closed the turn's stream before the turn ended".into());
                }
                Ok(_) => {}
                Err(e) => {
                    let why = client_error(e.into());
                    return self.broke(format!("the turn's stream broke: {why}"));
                }
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if data.is_empty() {
                    continue;
                }
                let Ok(data) = serde_json::from_str::<Value>(&data) else {
                    return self.broke(format!("the daemon sent an unreadable `{event}` event"));
                };
                self.ended = matches!(event.as_str(), "done" | "error");
                return Some(Ok(TurnStreamEvent { event, data }));
            }
            if let Some(name) = line.strip_prefix("event:") {
                event = name.trim().to_string();
            } else if let Some(more) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(more.strip_prefix(' ').unwrap_or(more));
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/common/turn_watchdog.rs"]
mod turn_watchdog;

#[cfg(test)]
#[path = "../../../test-support/patience.rs"]
pub(crate) mod patience;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::disallowed_methods
)]
mod tests {
    use super::turn_watchdog::step;
    use super::*;
    use crate::SyntheticModel;
    use ouro_arc::{ArcStore, BackupReceipt, KIND_EPISODES};
    use ouro_core::ManualClock;
    use sha2::Sha256;
    use std::fs;

    /// 2026-12-14T10:30:00.123Z.
    const T0: u64 = 1_797_244_200_123;
    const DAY: u64 = 86_400_000;
    const FIRST: &str = "ouro-20261214T103000.123Z.db";
    const SECOND: &str = "ouro-20261215T103000.123Z.db";

    fn write_bundle(root: &Path) {
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::write(root.join(".gitignore"), "state/\n").unwrap();
        fs::write(
            root.join("agent.json"),
            json!({
                "name": "keeper",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("psyche").join("SOUL.md"), "I keep promises.").unwrap();
    }

    #[test]
    fn a_turn_in_doubt_at_start_runs_once_its_process_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let store = daemon.arc_store().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd", ["/C", "pause"])
        } else {
            ("sh", ["-c", "read x"])
        };
        let mut old = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut payload = json!(TurnRequest::new("desk", "hello"));
        payload["inbound_key"] = json!("k");
        payload["owner"] = json!({"boot": "gone", "owner_pid": old.id()});
        let event = ouro_arc::InboundEvent {
            transport: "test",
            idempotency_key: "k",
            payload: &payload,
        };
        store.record_inbound(&event, T0).unwrap();
        store.begin_turn("k", 3, T0).unwrap();
        let turn = || store.turn_attempt("k").unwrap().unwrap();

        let model = Arc::new(SyntheticModel);
        let config = ControlConfig::default();
        let server = ControlServer::start(Arc::clone(&daemon), model, None, config).unwrap();
        let state = Arc::downgrade(&server.state);
        let watching = std::thread::spawn(move || recheck_turns(&state, Duration::from_millis(5)));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!watching.is_finished());
        assert_eq!(turn().attempts, 1, "its process may still run it");
        // Closing its input may not end it: on macOS another test's process can hold the pipe open.
        std::io::Write::write_all(&mut old.stdin.take().unwrap(), b"\n").unwrap();
        old.wait().unwrap();
        watching.join().unwrap();
        while turn().status != ouro_arc::TurnStatus::Completed {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(turn().attempts, 2);

        // Nothing is looked at for a server that is gone.
        drop(server);
        recheck_turns(&Weak::new(), Duration::from_secs(60));
    }

    #[test]
    fn a_start_waits_for_a_busy_database_and_then_goes_on_with_the_turn_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let store = daemon.arc_store().unwrap();
        let mut payload = json!(TurnRequest::new("desk", "hello"));
        payload["inbound_key"] = json!("k");
        // A process that is long gone.
        payload["owner"] = json!({"boot": "gone", "owner_pid": u32::MAX >> 1});
        let event = ouro_arc::InboundEvent {
            transport: "test",
            idempotency_key: "k",
            payload: &payload,
        };
        store.record_inbound(&event, T0).unwrap();
        store.begin_turn("k", 3, T0).unwrap();

        let holder = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Longer than one try waits for the lock.
        let held = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            holder.execute_batch("ROLLBACK").unwrap();
        });
        let (model, config) = (Arc::new(SyntheticModel), ControlConfig::default());
        let _server = ControlServer::start(Arc::clone(&daemon), model, None, config).unwrap();
        held.join().unwrap();
        let turn = || store.turn_attempt("k").unwrap().unwrap();
        while turn().status != ouro_arc::TurnStatus::Completed {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(turn().attempts, 2);
    }

    #[cfg(windows)]
    #[test]
    fn windows_late_command_wakes_the_idle_recheck_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let server = ControlServer::start(
            daemon.clone(),
            Arc::new(SyntheticModel),
            None,
            ControlConfig::default(),
        )
        .unwrap();
        assert!(!daemon.has_turns_in_doubt());
        let gate = root.join("state/foreground-jobs/late.job");
        let waiting = "{\"session\":\"late\",\"invocation\":\"late\"}\nobserving\n";
        fs::write(&gate, waiting).unwrap();
        let watching = {
            let state = Arc::downgrade(&server.state);
            let daemon = daemon.clone();
            std::thread::spawn(move || {
                if daemon.foreground_exits.wait_for_pending() {
                    recheck_turns(&state, Duration::from_millis(5));
                }
            })
        };
        let client = server.client();
        let (done, result) = std::sync::mpsc::channel();
        let caller = std::thread::spawn(move || {
            done.send(client.post_message("late", &json!({"message":"hello","inbound_key":"new"})))
                .unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !daemon.has_turns_in_doubt() {
            assert!(std::time::Instant::now() < deadline && !caller.is_finished());
            std::thread::yield_now();
        }
        assert!(
            daemon
                .arc_store()
                .unwrap()
                .turn_attempt("new")
                .unwrap()
                .is_none()
        );
        fs::write(gate, format!("{waiting}exited\n")).unwrap();
        result
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .unwrap();
        caller.join().unwrap();
        watching.join().unwrap();
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .turn_attempt("new")
                .unwrap()
                .unwrap()
                .attempts,
            1
        );
    }

    /// A daemon on a fresh bundle at `T0`, with one episode, serving the Control API.
    fn serve(dir: &Path) -> (PathBuf, Arc<ManualClock>, Arc<Daemon>, ControlServer) {
        let root = dir.join("keeper.ouro");
        write_bundle(&root);
        let clock = Arc::new(ManualClock::new(T0));
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>),
        );
        daemon.capture_test_telemetry();
        daemon
            .arc_store()
            .unwrap()
            .put_record(
                KIND_EPISODES,
                "tuesday",
                &json!({"summary": "Kept Tuesday free"}),
            )
            .unwrap();
        let server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            None,
            ControlConfig {
                write_descriptor: false,
                ..ControlConfig::default()
            },
        )
        .unwrap();
        (root, clock, daemon, server)
    }

    #[test]
    fn an_answer_whose_asker_gave_up_still_shows_as_progress() {
        let dir = tempfile::tempdir().unwrap();
        let (root, clock, daemon, server) = serve(dir.path());
        let shown = || {
            daemon.progress.write(&root, T0, || T0).unwrap();
            crate::heart::progress::read(&root, T0).unwrap()
        };
        assert_eq!(shown().answered_ms, T0, "it has kept nobody waiting yet");
        clock.advance(1_000);
        let mut asker = TcpStream::connect(server.local_addr()).unwrap();
        write!(
            asker,
            "GET /v1/health HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
            server.local_addr(),
            server.bearer_token()
        )
        .unwrap();
        drop(asker);
        let began = std::time::Instant::now();
        while shown().answered_ms == T0 && began.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shown().answered_ms, T0 + 1_000);
        assert!(shown().moves >= 2, "{:?}", shown());
    }

    #[test]
    fn progress_that_cannot_be_written_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        // In the way of the file.
        fs::create_dir_all(root.join("state/progress.json/taken")).unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        daemon.capture_test_telemetry();
        let _server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            None,
            ControlConfig::default(),
        )
        .unwrap();
        let told = || {
            let events = daemon.telemetry();
            let told = events.iter().filter(|e| e.name == "progress_not_written");
            told.count()
        };
        let began = Instant::now();
        while told() == 0 && began.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(told(), 1);
    }

    #[test]
    fn starting_settles_a_turn_the_last_run_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let arc = daemon.arc_store().unwrap();
        let payload = json!({"session": "habit:heartbeat"});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "habit",
                idempotency_key: "habit:heartbeat:1",
                payload: &payload,
            },
            T0,
        )
        .unwrap();
        arc.begin_turn("habit:heartbeat:1", 3, T0).unwrap();
        let _server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            None,
            ControlConfig {
                write_descriptor: false,
                ..ControlConfig::default()
            },
        )
        .unwrap();
        // An older version saved too little of the turn to run it again, and it says so.
        let turn = arc.turn_attempt("habit:heartbeat:1").unwrap().unwrap();
        assert_eq!(turn.status, ouro_arc::TurnStatus::Abandoned);
        assert!(turn.last_error.unwrap().contains("older version"));
    }

    fn backups(root: &Path) -> PathBuf {
        root.join("state").join("backups")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    fn sha256_hex(path: &Path) -> String {
        Sha256::digest(fs::read(path).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The next `backup_created` frame on the event bus.
    fn next_backup_event(rx: &mpsc::Receiver<String>) -> Value {
        loop {
            let frame: Value =
                serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
            if frame["type"] == "backup_created" {
                return frame;
            }
        }
    }

    #[test]
    fn post_backup_writes_a_verified_copy_under_state_backups_and_keeps_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let (root, clock, daemon, mut server) = serve(dir.path());
        let (_, events) = server.events().subscribe();
        let client = server.client();

        let reply = client.backup(None).unwrap();
        let first = std::path::absolute(backups(&root).join(FIRST)).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["path"], json!(first));
        let bytes = fs::metadata(&first).unwrap().len();
        assert!(bytes > 0);
        assert_eq!(reply["bytes"], bytes);
        assert_eq!(reply["sha256"], sha256_hex(&first));
        assert_eq!(reply["integrity_ok"], true);
        assert_eq!(reply["created_at_ms"], T0);
        assert_eq!(reply["keep"], DEFAULT_BACKUP_KEEP);
        assert_eq!(reply["pruned"], json!([]));
        assert!(reply.get("prune_errors").is_none());
        let shown = Path::new("state").join("backups").join(FIRST);
        assert_eq!(
            reply["summary"],
            format!(
                "Backed up the live database to {}: {bytes} bytes, integrity check ok. Keeps \
                 up to 7 backups; none removed.",
                shown.display()
            )
        );
        assert_eq!(names(&backups(&root)), [FIRST]);

        // The copy opens on its own and holds what the daemon had written.
        let scratch = tempfile::tempdir().unwrap();
        let restored = scratch.path().join("ouro.db");
        fs::copy(&first, &restored).unwrap();
        let store = ArcStore::open(&restored).unwrap();
        assert!(
            store
                .get_record(KIND_EPISODES, "tuesday")
                .unwrap()
                .is_some()
        );

        let event = next_backup_event(&events);
        assert_eq!(event["ts_ms"], T0);
        assert_eq!(
            event["data"],
            json!({
                "path": first,
                "bytes": bytes,
                "sha256": reply["sha256"],
                "keep": DEFAULT_BACKUP_KEEP,
                "pruned": 0,
            })
        );
        let created: Vec<_> = daemon
            .telemetry()
            .into_iter()
            .filter(|e| e.name == "backup_created")
            .collect();
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].component, "control_api");
        assert_eq!(created[0].level, Level::Info);
        assert_eq!(created[0].attrs["bytes"], bytes);
        assert_eq!(created[0].attrs["pruned"], 0);

        // A day later, keeping one: the new backup replaces the first.
        clock.advance(DAY);
        let reply = client.backup(Some(1)).unwrap();
        let second = std::path::absolute(backups(&root).join(SECOND)).unwrap();
        assert_eq!(reply["path"], json!(second));
        assert_eq!(reply["keep"], 1);
        assert_eq!(reply["pruned"], json!([first]));
        assert!(
            reply["summary"]
                .as_str()
                .unwrap()
                .ends_with("Keeps up to 1 backup; removed 1 old file."),
            "{}",
            reply["summary"]
        );
        assert_eq!(names(&backups(&root)), [SECOND]);
        assert_eq!(next_backup_event(&events)["data"]["pruned"], 1);

        // `null` asks for the default.
        clock.advance(DAY);
        let (status, reply) = client.post("/v1/backup", &json!({"keep": null})).unwrap();
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["keep"], DEFAULT_BACKUP_KEEP);
        server.shutdown();
    }

    #[test]
    fn post_backup_refuses_a_bad_keep_or_body_before_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _clock, _daemon, mut server) = serve(dir.path());
        let client = server.client();
        let bad_keep = [
            json!({"keep": 0}),
            json!({"keep": MAX_BACKUP_KEEP + 1}),
            json!({"keep": -1}),
            json!({"keep": 2.5}),
            json!({"keep": "7"}),
        ];
        for body in bad_keep {
            let (status, reply) = client.post("/v1/backup", &body).unwrap();
            assert_eq!(status, 400, "{body}");
            assert_eq!(reply["ok"], false);
            assert_eq!(reply["error"]["code"], "invalid_keep", "{body}");
            let message = reply["error"]["message"].as_str().unwrap();
            assert!(message.contains("from 1 to 100"), "{message}");
            assert!(message.contains("leave it out to keep 7"), "{message}");
        }
        for (body, says) in [
            (json!({"kep": 30}), "unknown field `kep`"),
            (
                json!({"keep": 3, "dest": "/tmp/x.db"}),
                "unknown field `dest`",
            ),
            (json!([7]), "must be a JSON object"),
            (json!(7), "must be a JSON object"),
        ] {
            let (status, reply) = client.post("/v1/backup", &body).unwrap();
            assert_eq!(status, 400, "{body}");
            assert_eq!(reply["error"]["code"], "invalid_body", "{body}");
            let message = reply["error"]["message"].as_str().unwrap();
            assert!(message.contains(says), "{message}");
        }
        assert!(!backups(&root).exists());
        server.shutdown();
    }

    #[test]
    fn post_backup_needs_the_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _clock, _daemon, mut server) = serve(dir.path());
        for token in ["", "not-the-token"] {
            let (status, reply) = ControlClient::new(server.base_url(), token)
                .post("/v1/backup", &json!({}))
                .unwrap();
            assert_eq!(status, 401);
            assert_eq!(reply["error"]["code"], "unauthorized");
        }
        assert!(!backups(&root).exists());
        server.shutdown();
    }

    #[test]
    fn a_surface_use_posted_by_the_cli_lands_in_the_usage_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, clock, daemon, server) = serve(dir.path());
        let client = server.client();
        client.record_use("cli", "status", true, "cli").unwrap();
        client.record_use("cli", "status", false, "cli").unwrap();
        let store = daemon.arc_store().unwrap();
        let report = crate::nerves::surface_usage::usage_report(
            &store,
            ouro_core::Clock::now_ms(clock.as_ref()),
            1,
            &[],
        )
        .unwrap();
        let status = report.iter().find(|u| u.name == "status").unwrap();
        assert_eq!(
            (status.kind.as_str(), status.calls, status.errors),
            ("cli", 2, 1)
        );

        let (code, reply) = client.post("/v1/usage", &json!({"kind": "cli"})).unwrap();
        assert_eq!(code, 400, "{reply}");
        assert_eq!(reply["error"]["code"], "invalid_usage");
    }

    #[test]
    fn a_daemon_leaves_the_descriptor_another_daemon_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let desc = DaemonDescriptor {
            pid: 7,
            addr: "127.0.0.1:1".into(),
            token: "t".into(),
            agent: "keeper".into(),
            started_at_ms: T0,
            #[cfg(unix)]
            process_start_token: None,
            #[cfg(windows)]
            windows_process: None,
            sense_socket: None,
            sense_socket_id: None,
        };
        write_descriptor(dir.path(), &desc).unwrap();
        #[cfg(windows)]
        {
            let mut previous = desc.clone();
            previous.token = "previous".into();
            assert!(previous.remove_if_current(dir.path()).is_err());
            let starting = Startup::begin(dir.path()).unwrap();
            assert!(desc.remove_if_current(dir.path()).is_err());
            drop(starting);
            assert_eq!(read_descriptor(dir.path()), Some(desc.clone()));
            {
                use std::os::windows::fs::OpenOptionsExt;
                let _held = std::fs::File::options()
                    .read(true)
                    // Share reads and writes, but not deletion.
                    .share_mode(1 | 2)
                    .open(DaemonDescriptor::path_for(dir.path()))
                    .unwrap();
                let error = desc.remove_if_current(dir.path()).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(32));
                assert_eq!(read_descriptor(dir.path()), Some(desc.clone()));
            }
        }
        remove_descriptor(dir.path(), 8);
        assert_eq!(read_descriptor(dir.path()), Some(desc));
        remove_descriptor(dir.path(), 7);
        assert_eq!(read_descriptor(dir.path()), None);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_accepts_a_record_removed_while_its_file_is_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let desc = DaemonDescriptor {
            pid: 7,
            addr: "127.0.0.1:1".into(),
            token: "t".into(),
            agent: "keeper".into(),
            started_at_ms: T0,
            windows_process: None,
            sense_socket: None,
            sense_socket_id: None,
        };
        let path = write_descriptor(dir.path(), &desc).unwrap();
        let held = std::fs::File::open(&path).unwrap();
        desc.remove_if_current_with(dir.path(), |path| {
            // The daemon deletes it after down checked ownership but before down deletes it.
            std::fs::remove_file(path).unwrap();
            let error = std::fs::remove_file(path).unwrap_err();
            assert!(!path.try_exists().unwrap());
            Err(error)
        })
        .unwrap();
        assert!(held.metadata().unwrap().len() > 0);
        assert!(!path.try_exists().unwrap());
        desc.remove_if_current(dir.path()).unwrap();
    }

    #[test]
    fn a_start_that_is_over_frees_the_lock_a_new_program_still_holds() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        let lock = Startup::lock(dir.path()).unwrap();
        let copy = lock.0.try_clone().unwrap();
        let starting = Startup::begin_identified(dir.path(), lock, Ok(Some((7, 11)))).unwrap();
        let owner = dir.path().join(Startup::OWNER);
        let StartupOwner(pid, started, _) =
            serde_json::from_slice(&fs::read(&owner).unwrap()).unwrap();
        assert_eq!((pid, started), (7, 11));
        assert!(Startup::lock(dir.path()).is_err());
        assert!(Startup::held(dir.path()));
        assert!(owner.exists());
        drop(starting);
        assert!(!owner.exists());
        let successor = Startup::lock(dir.path()).unwrap();
        drop(copy);
        assert!(Startup::lock(dir.path()).is_err());
        drop(successor);
        assert!(Startup::lock(dir.path()).is_ok());
    }

    #[test]
    fn startup_setup_errors_release_copied_locks_without_removing_an_owner() {
        for failure in ["inspection", "missing", "persist"] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("state")).unwrap();
            let owner = dir.path().join(Startup::OWNER);
            if failure == "persist" {
                fs::create_dir(&owner).unwrap();
            } else {
                fs::write(&owner, "previous owner").unwrap();
            }
            let lock = Startup::lock(dir.path()).unwrap();
            let copy = lock.0.try_clone().unwrap();
            let identity = match failure {
                "inspection" => Err(std::io::Error::other("synthetic inspection failure")),
                "missing" => Ok(None),
                _ => Ok(Some((7, 11))),
            };
            assert!(Startup::begin_identified(dir.path(), lock, identity).is_err());
            if failure == "persist" {
                assert!(owner.is_dir());
            } else {
                assert_eq!(fs::read_to_string(&owner).unwrap(), "previous owner");
            }
            let successor = Startup::lock(dir.path()).unwrap();
            drop(copy);
            assert!(Startup::lock(dir.path()).is_err());
            drop(successor);
            assert!(Startup::lock(dir.path()).is_ok());
        }
    }

    #[test]
    fn startup_shared_probe_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        drop(Startup::lock(dir.path()).unwrap());
        let probe = fs::File::open(dir.path().join(Startup::LOCK)).unwrap();
        let copy = probe.try_clone().unwrap();
        assert!(!StartupLock::held(probe));
        let successor = Startup::lock(dir.path()).unwrap();
        drop(copy);
        assert!(Startup::held(dir.path()));
        assert!(Startup::lock(dir.path()).is_err());
        drop(successor);
        assert!(!Startup::held(dir.path()));
        assert!(Startup::lock(dir.path()).is_ok());
    }

    #[test]
    fn startup_ownership_outlasts_the_descriptor_and_ignores_stale_stamps() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Startup::begin(dir.path()).unwrap();
        assert!(Startup::in_progress(dir.path()));
        for phase in [DaemonPhase::Running, DaemonPhase::Stopping] {
            owner.set_phase(phase).unwrap();
            assert!(!Startup::in_progress(dir.path()));
            assert!(read_descriptor(dir.path()).is_none());
            assert!(Startup::begin(dir.path()).is_err());
            assert!(
                matches!(Startup::active(dir.path()), Some((pid, p)) if pid == std::process::id() && p == phase)
            );
        }
        let stamp = fs::read(&owner.owner).unwrap();
        drop(owner);
        fs::write(dir.path().join(Startup::OWNER), stamp).unwrap();
        assert!(
            Startup::active(dir.path()).is_none(),
            "a leftover stamp is not ownership"
        );
        let next = Startup::begin(dir.path()).unwrap();
        let wrong = StartupOwner(
            std::process::id(),
            next.identity.1.wrapping_add(1),
            DaemonPhase::Stopping,
        );
        fs::write(&next.owner, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert!(
            Startup::active(dir.path()).is_none(),
            "a reused pid is not the owner"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "process helper for process_identity_startup_survives_a_different_locale"]
    fn process_identity_startup_owner() {
        let root = std::env::current_dir().unwrap();
        let _owner = Startup::begin(&root).unwrap();
        fs::write(root.join("ready"), "").unwrap();
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "process helper for process_identity_startup_survives_a_different_locale"]
    fn process_identity_startup_reader() {
        let root = std::env::current_dir().unwrap();
        assert!(Startup::in_progress(&root));
        assert!(!Startup::starter(&root).unwrap().is_gone(&root));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_identity_startup_survives_a_different_locale() {
        let root = tempfile::tempdir().unwrap();
        let helper = |name: &str, zone: &str, locale: &str| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            let module = module_path!().split_once("::").unwrap().1;
            command
                .args(["--ignored", "--exact", &format!("{module}::{name}")])
                .current_dir(root.path())
                .env("TZ", zone)
                .env("LC_ALL", locale);
            command
        };
        let mut owner = helper("process_identity_startup_owner", "UTC", "C")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        crate::patience::until("the startup owner writes its stamp", || {
            root.path().join("ready").exists()
        });
        let read = helper(
            "process_identity_startup_reader",
            "Asia/Tokyo",
            "en_US.UTF-8",
        )
        .status();
        std::io::Write::write_all(&mut owner.stdin.take().unwrap(), b"\n").unwrap();
        assert!(owner.wait().unwrap().success());
        assert!(read.unwrap().success());
    }

    #[test]
    fn a_restart_says_whether_launchd_took_it_and_the_daemon_stays_up_when_not() {
        assert_eq!(restart_reply(Ok(())).code, 200);
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, _daemon, server) = serve(dir.path());
        let api = server.client();
        let e = api.action("restart", &json!({})).unwrap_err();
        assert!(e.starts_with("HTTP 409: no LaunchAgent in"), "{e}");
        assert!(api.health().is_ok());
    }

    #[test]
    fn a_restart_for_an_update_never_counts_against_the_turns_it_cuts_off() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, server) = serve(dir.path());
        let store = daemon.arc_store().unwrap();
        let event = ouro_arc::InboundEvent {
            transport: "cli",
            idempotency_key: "long",
            payload: &json!({}),
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn("long", 3, 1).unwrap();
        for (update, counts) in [(false, 1), (true, 0)] {
            let _ = server
                .client()
                .action("restart", &json!({"update": update}));
            let turn = store.turn_attempt("long").unwrap().unwrap();
            assert_eq!(turn.fruitless, counts, "{update}");
        }
    }

    #[test]
    fn a_failed_backup_is_a_500_with_the_reason_and_an_error_event() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _clock, daemon, mut server) = serve(dir.path());
        // A file where the backups folder goes.
        fs::write(backups(&root), "in the way").unwrap();

        let (status, reply) = server.client().post("/v1/backup", &json!({})).unwrap();
        assert_eq!(status, 500, "{reply}");
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "backup_failed");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(message.contains("backups"), "{message}");
        let failed: Vec<_> = daemon
            .telemetry()
            .into_iter()
            .filter(|e| e.name == "backup_failed")
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].level, Level::Error);
        assert_eq!(failed[0].attrs["error"], message);
        assert_eq!(fs::read_to_string(backups(&root)).unwrap(), "in the way");
        server.shutdown();
    }

    fn receipt(pruned: Vec<PathBuf>, prune_errors: Vec<String>) -> OnlineBackupReceipt {
        OnlineBackupReceipt {
            backup: BackupReceipt {
                path: std::path::absolute("bundle/state/backups")
                    .unwrap()
                    .join(FIRST),
                bytes: 4096,
                sha256: "0".repeat(64),
                integrity_ok: true,
                created_at_ms: T0,
            },
            keep: 3,
            pruned,
            prune_errors,
        }
    }

    #[test]
    fn the_reply_summary_counts_what_was_removed_and_what_could_not_be() {
        let shown = Path::new("state").join("backups").join(FIRST);
        let old = |n: u8| PathBuf::from(format!("old-{n}.db"));
        let reply = backup_reply(
            Path::new("bundle"),
            &receipt(
                vec![old(1), old(2)],
                vec!["could not remove old-3.db: permission denied".into()],
            ),
        )
        .unwrap();
        assert_eq!(
            reply["summary"],
            format!(
                "Backed up the live database to {}: 4096 bytes, integrity check ok. Keeps up \
                 to 3 backups; removed 2 old files. Could not remove 1; see `prune_errors`.",
                shown.display()
            )
        );
        assert_eq!(
            reply["prune_errors"],
            json!(["could not remove old-3.db: permission denied"])
        );

        // A bundle the backup is not inside is named by the backup's full path.
        let elsewhere = backup_reply(Path::new("/nowhere/else"), &receipt(vec![], vec![])).unwrap();
        let summary = elsewhere["summary"].as_str().unwrap();
        assert!(
            summary.contains(&receipt(vec![], vec![]).backup.path.display().to_string()),
            "{summary}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_receipt_that_is_not_utf8_is_an_error_not_a_panic() {
        use std::os::unix::ffi::OsStrExt;
        let mut odd = receipt(vec![], vec![]);
        odd.pruned = vec![PathBuf::from(std::ffi::OsStr::from_bytes(b"old-\xff.db"))];
        let err = backup_reply(Path::new("bundle"), &odd).unwrap_err();
        assert_eq!(err.code(), "control_api_error");
        assert!(err.to_string().contains("backup receipt"), "{err}");
    }

    /// The events a client reads back from what a daemon wrote.
    fn events_of(raw: &str) -> Vec<std::result::Result<TurnStreamEvent, String>> {
        let reader: Box<dyn Read + Send + Sync> =
            Box::new(std::io::Cursor::new(raw.as_bytes().to_vec()));
        TurnEvents {
            reader: BufReader::new(reader),
            ended: false,
        }
        .collect()
    }

    fn event(name: &str, data: Value) -> std::result::Result<TurnStreamEvent, String> {
        Ok(TurnStreamEvent {
            event: name.into(),
            data,
        })
    }

    #[test]
    fn a_turn_stream_reads_back_event_by_event_and_ends_with_its_last() {
        let raw = [
            ": still working\n\n".to_string(),
            sse("delta", &json!({"text": "Hi"})),
            "event:tool_start\r\ndata:{\"id\": \"t1\",\r\ndata: \"name\": \"read_file\"}\r\n\r\n"
                .to_string(),
            sse("done", &json!({"text": "Hi", "status": "completed"})),
            sse("delta", &json!({"text": "never read"})),
        ]
        .concat();
        assert_eq!(
            events_of(&raw),
            vec![
                event("delta", json!({"text": "Hi"})),
                event("tool_start", json!({"id": "t1", "name": "read_file"})),
                event("done", json!({"text": "Hi", "status": "completed"})),
            ]
        );
        let failed = sse("error", &json!({"ok": false}));
        assert_eq!(
            events_of(&failed),
            vec![event("error", json!({"ok": false}))]
        );
    }

    #[test]
    fn a_turn_stream_that_breaks_says_so_once() {
        assert_eq!(
            events_of(&sse("delta", &json!({"text": "Hi"}))),
            vec![
                event("delta", json!({"text": "Hi"})),
                Err("the daemon closed the turn's stream before the turn ended".into()),
            ]
        );
        assert_eq!(
            events_of("event: delta\ndata: {not json\n\n"),
            vec![Err("the daemon sent an unreadable `delta` event".into())]
        );
    }

    #[test]
    fn a_streamed_turn_ends_with_the_reply_the_messages_route_gives() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, server) = serve(dir.path());
        let (_, bus) = server.events().subscribe();
        let streamed = server
            .client()
            .stream_turn(&json!({"session": "desk", "message": "hello there"}))
            .unwrap();
        let TurnStream::Events(events) = streamed else {
            panic!("this daemon streams turns: {streamed:?}");
        };
        let events: Vec<TurnStreamEvent> = events.map(Result::unwrap).collect();
        let (last, said) = events.split_last().unwrap();
        assert_eq!(last.event, "done", "{events:?}");
        assert_eq!(last.data["status"], "completed");
        assert_eq!(last.data["session"], "desk");
        assert_eq!(last.data["role"], "assistant");
        let text: String = said
            .iter()
            .map(|e| {
                assert_eq!(e.event, "delta");
                e.data["text"].as_str().unwrap()
            })
            .collect();
        assert_eq!(
            json!(text),
            last.data["text"],
            "the deltas add up to the reply"
        );
        assert!(daemon.active_turns(None).is_empty());
        let published: Vec<Value> = bus
            .try_iter()
            .map(|frame| serde_json::from_str::<Value>(&frame).unwrap()["type"].clone())
            .collect();
        assert_eq!(published, [json!("turn_started"), json!("turn_completed")]);
    }

    #[test]
    fn streaming_and_stopping_turns_need_the_token_and_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, _daemon, server) = serve(dir.path());
        let stranger = ControlClient::new(server.base_url(), "not-the-token");
        let refused = stranger
            .stream_turn(&json!({"session": "desk", "message": "hi"}))
            .unwrap_err();
        assert!(refused.starts_with("HTTP 401: "), "{refused}");
        let refused = stranger.cancel_turn("desk").unwrap_err();
        assert!(refused.starts_with("HTTP 401: "), "{refused}");

        let client = server.client();
        assert_eq!(
            client.stream_turn(&json!({"message": "hi"})).unwrap_err(),
            "HTTP 400: `session` (non-empty string) is required: the conversation the turn runs in"
        );
        assert_eq!(
            client
                .stream_turn(&json!({"session": "desk", "lane": "sideways", "message": "hi"}))
                .unwrap_err(),
            "HTTP 400: unknown lane `sideways`; use outward or inner"
        );
        assert_eq!(
            client.cancel_turn("desk").unwrap(),
            json!({
                "ok": true,
                "session": "desk",
                "cancelled": false,
                "summary": "No turn is running in session `desk`, so there was nothing to stop.",
            })
        );
    }

    #[test]
    fn a_stopped_turn_refuses_its_next_model_call_and_cancels_the_ones_it_made() {
        let turns = ApiTurns::default();
        let turn = turns.register("desk", None, None, None, T0);
        let model = turn_model(&turn, Arc::new(SyntheticModel), None);
        let request = ModelRequest::new("outward", "synthetic-1", Vec::new());
        let made = CancelToken::new();
        assert!(model.complete(&request, &made).is_ok());
        assert!(!turns.stop("elsewhere", Which::First, T0));
        assert!(!made.is_cancelled());
        assert!(turns.stop("desk", Which::First, T0));
        assert!(made.is_cancelled(), "the call it made is cancelled");
        let next = CancelToken::new();
        assert!(matches!(
            model.complete(&request, &next),
            Err(ModelError::Cancelled)
        ));
        assert!(next.is_cancelled(), "and the next is refused");
        let queued = turns.register("desk", Some("q".into()), None, None, T0);
        assert!(turns.stop("desk", Which::Sent("q"), T0));
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, _server) = serve(dir.path());
        turn.ended(&daemon, false);
        queued.ended(&daemon, false);
        assert!(
            model.complete(&request, &CancelToken::new()).is_err(),
            "a sub-agent that outlives the turn is refused too"
        );
        assert!(
            !turns.stop("desk", Which::First, T0),
            "finished turns are off the list"
        );
        assert_eq!(
            turn_error(&DaemonError::Turn(TurnError::Model(ModelError::Cancelled))),
            json!({"ok": false, "error": {
                "code": "cancelled",
                "message": "the turn was stopped before it finished",
            }})
        );
    }

    /// Asks for one tool, then stands still until the turn is stopped, finishes once `go` is set
    /// or is rate limited once `limited` is.
    #[derive(Default)]
    struct Stalls {
        go: AtomicBool,
        limited: AtomicBool,
    }

    struct ReleaseStalls(Arc<Stalls>);

    impl Drop for ReleaseStalls {
        fn drop(&mut self) {
            self.0.go.store(true, Ordering::SeqCst);
        }
    }

    impl ModelExecutor for Stalls {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            if request.messages.len() < 3 {
                let call = ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "arc_query".into(),
                    input: json!({"kind": "cares"}),
                };
                return Ok(Box::new(
                    [
                        Ok(ModelEvent::Block(call)),
                        Ok(ModelEvent::Stop(ouro_core::StopReason::ToolUse)),
                    ]
                    .into_iter(),
                ));
            }
            while !self.go.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                if self.limited.load(Ordering::SeqCst) {
                    return Err(ModelError::RateLimited {
                        retry_after_ms: Some(1),
                    });
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            SyntheticModel.complete(request, cancel)
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < give_up, "never saw: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A server on a [`Stalls`] model, a turn in session `desk` two model steps in, and the
    /// connection waiting for its reply.
    fn stalled(
        dir: &Path,
    ) -> (
        Arc<Stalls>,
        Arc<ManualClock>,
        Arc<Daemon>,
        ControlServer,
        TcpStream,
    ) {
        stalled_on(dir, "conversations/desk/messages")
    }

    /// [`stalled`], with the turn asked for at `path`.
    fn stalled_on(
        dir: &Path,
        path: &str,
    ) -> (
        Arc<Stalls>,
        Arc<ManualClock>,
        Arc<Daemon>,
        ControlServer,
        TcpStream,
    ) {
        step("opening the synthetic bundle");
        let root = dir.join("keeper.ouro");
        write_bundle(&root);
        let clock = Arc::new(ManualClock::new(T0));
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>),
        );
        let model = Arc::new(Stalls::default());
        step("starting the Control API");
        let server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
            None,
            ControlConfig {
                write_descriptor: false,
                ..ControlConfig::default()
            },
        )
        .unwrap();
        let body =
            json!({"session": "desk", "message": "tidy up", "inbound_key": "k-1"}).to_string();
        step("connecting and sending the turn");
        let mut client = TcpStream::connect(server.local_addr()).unwrap();
        write!(
            client,
            "POST /v1/{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}",
            server.bearer_token(),
            body.len()
        )
        .unwrap();
        step("waiting for two model steps");
        until("two model steps", || {
            server.state.turns.steps("desk") == Some(2)
        });
        (model, clock, daemon, server, client)
    }

    /// On Windows the program used to get a copy of the connection, and its exit threw away the
    /// reply (#5105).
    #[test]
    fn a_reply_not_read_yet_outlives_a_program_started_during_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _clock, _daemon, _server, mut client) =
            stalled_on(dir.path(), "conversations/desk/messages");
        let name = if cfg!(windows) { "sort" } else { "cat" };
        let mut program = std::process::Command::new(name)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        model.go.store(true, Ordering::SeqCst);
        let mut waiting = vec![0; 64 * 1024];
        client.set_read_timeout(Some(HTTP_IO_TIMEOUT)).unwrap();
        until("the reply to arrive", || {
            let n = client.peek(&mut waiting).unwrap();
            String::from_utf8_lossy(&waiting[..n]).contains("\r\n\r\n{")
        });
        // Time for the daemon to close its own side, so that the program's copy is the last.
        std::thread::sleep(Duration::from_millis(200));
        program.kill().unwrap();
        program.wait().unwrap();
        let mut reply = String::new();
        let read = client.read_to_string(&mut reply);
        assert!(
            read.is_ok() && reply.contains("\r\n\r\n{"),
            "{read:?} {reply}"
        );
    }

    /// Passes `minutes`, looking at the turns after each. The server looks every few seconds too, so
    /// a test that counts idle minutes first fixes where the count starts.
    fn pass_minutes(clock: &ManualClock, server: &ControlServer, minutes: u64) {
        for _ in 0..minutes {
            clock.advance(60_000);
            turns::sweep(&server.state);
        }
    }

    fn why_it_ended(root: &Path) -> Option<String> {
        rusqlite::Connection::open(ouro_arc::bundle_db_path(root))
            .unwrap()
            .query_row(
                "SELECT last_error FROM turn_attempts WHERE inbound_key = 'k-1'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// What `doctor` says about the turns that failed.
    fn failed_turn(daemon: &Daemon) -> Option<String> {
        let mut doctor = daemon.doctor();
        crate::imessage_health::extend_doctor(daemon, None, &mut doctor);
        let found = doctor["diagnostics"].as_array().unwrap();
        let failed = found.iter().find(|d| d["code"] == "turn_failed_recently")?;
        Some(format!("{} Fix: {}", failed["message"], failed["repair"]))
    }

    fn run_detached_turn(expected_stall: Option<&str>) {
        turn_watchdog::run(
            "control_api::tests::detached_turn_process",
            "detached turn",
            expected_stall,
        )
    }

    #[test]
    fn a_stalled_detached_turn_fails_with_its_last_step_before_the_job_is_cancelled() {
        run_detached_turn(Some(
            "waiting for the detached turn without advancing the clock",
        ));
    }

    #[test]
    fn a_detached_turn_that_stands_still_is_stopped_and_its_agent_told_once() {
        run_detached_turn(None);
    }

    #[test]
    #[ignore = "run in its own process by the detached-turn tests"]
    fn detached_turn_process() {
        step("creating the detached turn fixture");
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let (model, clock, daemon, server, client) = stalled(dir.path());

        // With its client waiting it is left alone. The first look finds its two steps, so the
        // count starts there: before any minute has passed, whether this look or the server's own.
        step("sweeping with the client still connected");
        turns::sweep(&server.state);
        pass_minutes(&clock, &server, 14);
        step("checking the connected turn's status");
        let status = server.client().status().unwrap();
        assert_eq!(status["detached_turns"], json!([]));

        step("disconnecting the client");
        drop(client);
        step("waiting for the client to be gone");
        until("the client gone", || {
            server.client().status().unwrap()["detached_turns"][0]["session"] == "desk"
        });
        step("reading the detached turn's status");
        let seen = server.client().status().unwrap()["detached_turns"][0].clone();
        assert_eq!(seen["state"], "running");
        assert_eq!(seen["model_steps"], 2);
        assert_eq!(seen["last_tool"], "arc_query");
        assert_eq!(seen["running_ms"], 14 * 60_000);
        assert_eq!(seen["since_progress_ms"], 14 * 60_000);
        assert_eq!(seen["transport"], "cli");
        assert!(seen["stopping_ms"].is_null());

        // In the stall control, withhold the sweep that would let the same wait finish.
        if !turn_watchdog::stall_at("waiting for the detached turn without advancing the clock") {
            step("sweeping to stop the detached turn");
            // One look adds at most a minute, so it has run for 16 but stood still for 15.
            clock.advance(2 * 60_000);
            turns::sweep(&server.state);
            step("waiting for the turn to stop");
        }
        until("the turn stopped", || {
            server.state.turns.steps("desk").is_none()
        });
        step("sweeping after the turn stopped");
        pass_minutes(&clock, &server, 30);
        step("reading the recorded stop reason");
        assert_eq!(
            why_it_ended(daemon.bundle().root()).unwrap(),
            "stood still: session `desk` made no tool call or model step for 15 minutes, stuck on `arc_query` with nobody waiting for its reply, so it was stopped"
        );
        step("checking the doctor's report");
        let failed = failed_turn(&daemon).unwrap();
        assert!(
            failed.contains("session `desk`") && failed.contains("stuck on `arc_query`"),
            "{failed}"
        );
        assert!(
            !failed.contains("restart") && !failed.contains(" cap"),
            "{failed}"
        );
        step("checking the agent was told once");
        let told: Vec<_> = daemon
            .arc_store()
            .unwrap()
            .list_scheduled_tasks()
            .unwrap()
            .into_iter()
            .filter(|t| t.title == "The turn in desk was stopped")
            .collect();
        assert_eq!(told.len(), 1);
        assert!(
            told[0]
                .prompt
                .contains("It ran for 16 minutes, took 2 model steps and last called `arc_query`."),
            "{}",
            told[0].prompt
        );
        // The scheduler may already be running the task that tells the agent, on this same model,
        // and shutting down waits for it.
        model.go.store(true, Ordering::SeqCst);
        step("shutting down the Control API");
        drop(server);
        step("dropping the daemon");
        drop(daemon);
        step("removing the detached turn fixture");
        drop(dir);
        step("detached turn finished");
    }

    /// On 2026-12-24 a turn failed after its MCP client had stopped waiting, and nobody heard of it.
    #[test]
    fn the_agent_is_told_at_once_of_a_failed_turn_only_when_its_client_has_gone() {
        for (path, leaves) in [
            ("conversations/desk/messages", true),
            ("conversations/desk/messages", false),
            ("turns/stream", true),
            ("turns/stream", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (model, _clock, daemon, server, mut client) = stalled_on(dir.path(), path);
            if leaves {
                drop(client);
                until("the client gone", || {
                    server.client().status().unwrap()["detached_turns"][0]["session"] == "desk"
                });
                model.limited.store(true, Ordering::SeqCst);
            } else {
                model.limited.store(true, Ordering::SeqCst);
                let mut reply = String::new();
                // Windows at times resets the connection once the whole reply has arrived.
                let read = client.read_to_string(&mut reply);
                assert!(reply.contains("rate limited"), "{read:?}: {reply}");
            }
            let told = || {
                let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
                let told = tasks
                    .iter()
                    .filter(|t| t.title == "Messages were left unanswered");
                told.map(|t| t.prompt.clone()).collect::<Vec<_>>()
            };
            if leaves {
                until("the agent told", || !told().is_empty());
                let told = told();
                assert_eq!(told.len(), 1, "{path}: {told:?}");
                assert!(
                    told[0].contains("`k-1`: turn failed: rate limited"),
                    "{told:?}"
                );
            }
            // Shutting down waits for the task that tells the agent, on this same model.
            model.go.store(true, Ordering::SeqCst);
            drop(server);
            assert_eq!(told().len(), usize::from(leaves), "{path}");
        }
    }

    #[test]
    fn an_unattended_turn_that_stands_still_is_stopped_and_its_client_told() {
        let dir = tempfile::tempdir().unwrap();
        let (model, clock, _daemon, server, _client) = stalled(dir.path());
        let api = server.client();
        let told = std::thread::spawn(move || {
            let body = json!({"session": "script", "message": "tidy up", "unattended": true});
            let TurnStream::Events(events) = api.stream_turn(&body).unwrap() else {
                panic!("the daemon streams turns");
            };
            events.last().unwrap().unwrap()
        });
        until("the script's two model steps", || {
            server.state.turns.steps("script") == Some(2)
        });
        let status = server.client().status().unwrap();
        let detached = status["detached_turns"].as_array().unwrap();
        assert_eq!(detached.len(), 1, "someone waits for the other: {status}");
        assert_eq!(detached[0]["session"], "script");
        pass_minutes(&clock, &server, 16);
        let last = told.join().unwrap();
        assert_eq!(last.event, "error");
        assert_eq!(last.data["error"]["code"], "cancelled");
        assert_eq!(server.state.turns.steps("desk"), Some(2));
        model.go.store(true, Ordering::SeqCst);
        until("the other turn done", || {
            server.state.turns.steps("desk").is_none()
        });
    }

    #[test]
    fn a_detached_turn_that_makes_progress_or_a_mac_that_slept_is_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let (model, clock, _daemon, server, client) = stalled(dir.path());
        drop(client);
        let token = server.state.turns.token("desk").unwrap();
        for _ in 0..10 {
            pass_minutes(&clock, &server, 14);
            token.beat();
        }
        // A call that may say nothing for an hour is not stopped at 15 minutes.
        let hour = token.within(Duration::from_secs(3600), ouro_core::Alive::Command);
        pass_minutes(&clock, &server, 50);
        assert!(!token.is_cancelled());
        token.beat();
        drop(hour);
        // Eight hours asleep is one look, not eight hours of standing still.
        pass_minutes(&clock, &server, 1);
        clock.advance(8 * 3_600_000);
        turns::sweep(&server.state);
        assert!(!token.is_cancelled());
        assert_eq!(server.state.turns.steps("desk"), Some(2));
        model.go.store(true, Ordering::SeqCst);
        until("the turn done", || {
            server.state.turns.steps("desk").is_none()
        });
    }

    #[test]
    fn a_sub_agent_that_stands_still_is_stopped_while_its_parent_waits() {
        use crate::hands::tools::child_registry::ChildRegistry;
        let dir = tempfile::tempdir().unwrap();
        let (model, clock, daemon, server, _client) = stalled(dir.path());
        let children = ChildRegistry::for_store(&daemon.arc_store().unwrap());
        let child = CancelToken::new();
        children.start(
            "sub-1",
            "desk",
            child.clone(),
            json!({"id": "sub-1"}),
            ouro_arc::Source::default(),
        );
        // Its count starts at the first look, and the server's own may come before the next minute.
        turns::sweep(&server.state);
        pass_minutes(&clock, &server, 14);
        assert!(!child.is_cancelled());
        pass_minutes(&clock, &server, 1);
        assert!(child.is_cancelled());
        model.go.store(true, Ordering::SeqCst);
        until("the turn done", || {
            server.state.turns.steps("desk").is_none()
        });
    }

    fn cancellation_body() -> Value {
        json!({"ok": false, "error": {"code": "turn_failed", "message": "turn failed: cancelled"}})
    }

    // The reply ends at Content-Length. A further read tests the socket's close instead.
    fn read_cancellation(input: impl Read) -> std::io::Result<Value> {
        let mut reader = BufReader::new(input);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if reader.read_line(&mut head)? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
        let mut lines = head.lines();
        assert_eq!(lines.next(), Some("HTTP/1.1 500 Internal Server Error"));
        let mut length = None;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            assert!(!name.eq_ignore_ascii_case("transfer-encoding"));
            if name.eq_ignore_ascii_case("content-length") {
                assert!(length.is_none(), "duplicate Content-Length");
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.expect("missing Content-Length")];
        reader.read_exact(&mut body)?;
        Ok(serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn cancel_stops_one_turn_keeps_why_and_names_the_others_running() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _clock, daemon, server, client) = stalled(dir.path());
        let _release = ReleaseStalls(model);
        let api = server.client();
        let caller = server.client().with_turn_timeout(HTTP_IO_TIMEOUT);
        let waiting = std::thread::spawn(move || {
            caller.post_message("other", &json!({"message": "tidy up"}))
        });
        until("the other turn's second step", || {
            server.state.turns.steps("other") == Some(2)
        });
        assert_eq!(api.cancel_turn("other").unwrap()["cancelled"], true);
        assert_eq!(
            waiting.join().unwrap().unwrap_err(),
            "HTTP 500: turn failed: cancelled"
        );
        assert!(!server.state.turns.token("desk").unwrap().is_cancelled());
        let status = api.status().unwrap();
        assert_eq!(
            status["active_turns"].as_array().unwrap().len(),
            1,
            "{status}"
        );
        assert_eq!(status["active_turns"][0]["session_id"], "desk", "{status}");
        assert_eq!(status["recent_turn_failures"]["count"], 0, "{status}");
        assert_eq!(
            api.cancel_turn("elsewhere").unwrap()["summary"],
            "No turn is running in session `elsewhere`, so there was nothing to stop. Turns are running in `desk`."
        );
        assert_eq!(api.cancel_turn("desk").unwrap()["cancelled"], true);
        client.set_read_timeout(Some(HTTP_IO_TIMEOUT)).unwrap();
        assert_eq!(read_cancellation(client).unwrap(), cancellation_body());
        assert!(daemon.active_turns(None).is_empty());
        assert_eq!(
            why_it_ended(daemon.bundle().root()).unwrap(),
            "stopped on request before it finished"
        );
        assert!(failed_turn(&daemon).is_none(), "someone chose that");
        let status = api.status().unwrap();
        assert_eq!(status["active_turns"], json!([]), "{status}");
        assert_eq!(status["recent_turn_failures"]["count"], 0, "{status}");
        assert!(api.health().is_ok(), "the daemon stays up");
    }

    #[test]
    fn cancellation_does_not_wake_the_model_before_its_reason_is_registered() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _clock, daemon, server, client) = stalled(dir.path());
        let _release = ReleaseStalls(model);
        let token = server.state.turns.token("desk").unwrap();
        let api = server.client();
        let mut cancelling = None;
        server.state.turns.with_listings_locked(|| {
            cancelling = Some(std::thread::spawn(move || api.cancel_turn("desk")));
            // A cancellation waiting for the listings must not release the model first.
            std::thread::sleep(Duration::from_millis(200));
            assert!(!token.is_cancelled(), "{:?}", failed_turn(&daemon));
            assert!(why_it_ended(daemon.bundle().root()).is_none());
        });
        assert_eq!(
            cancelling.unwrap().join().unwrap().unwrap()["cancelled"],
            true
        );
        assert_eq!(read_cancellation(client).unwrap(), cancellation_body());
        assert_eq!(
            why_it_ended(daemon.bundle().root()).as_deref(),
            Some(crate::imessage_health::STOPPED_ON_REQUEST)
        );
        assert!(failed_turn(&daemon).is_none());
    }

    #[test]
    fn cancellation_is_not_a_failure_before_the_api_listing_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, server) = serve(dir.path());
        let model = Arc::new(Stalls::default());
        let turn = server
            .state
            .turns
            .register("desk", Some("k-1".into()), None, None, T0);
        let executor = turn_model(&turn, model.clone(), None);
        std::thread::scope(|scope| {
            let _release_model = ReleaseStalls(model.clone());
            let (finished, outcome) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let daemon = &daemon;
            let running = scope.spawn(move || {
                let mut req = TurnRequest::new("desk", "tidy up");
                req.inbound_key = Some("k-1".into());
                let ran = daemon.run_turn_arc(&req, executor);
                finished.send(()).unwrap();
                released.recv().unwrap();
                turn.ended(daemon, completed(&ran));
                ran
            });
            super::patience::until("the turn's second model step", || {
                server.state.turns.steps("desk") == Some(2)
            });
            assert_eq!(
                server.client().cancel_turn("desk").unwrap()["cancelled"],
                true
            );
            outcome.recv().unwrap();
            let status = server.client().status().unwrap();
            let failed = failed_turn(daemon);
            let reason = why_it_ended(daemon.bundle().root());
            release.send(()).unwrap();
            assert_eq!(
                running.join().unwrap().unwrap_err().to_string(),
                "turn failed: cancelled"
            );
            assert_eq!(
                reason.as_deref(),
                Some(crate::imessage_health::STOPPED_ON_REQUEST)
            );
            assert_eq!(status["recent_turn_failures"]["count"], 0, "{status}");
            assert!(failed.is_none(), "{failed:?}");
            eprintln!(
                "HTTP status before API retirement: failures={}, journal reason={reason:?}",
                status["recent_turn_failures"]["count"]
            );
        });
    }

    #[test]
    fn a_provider_failure_is_not_relabelled_by_a_late_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, server) = serve(dir.path());
        let model = Arc::new(Stalls::default());
        model.limited.store(true, Ordering::SeqCst);
        let turn = server
            .state
            .turns
            .register("desk", Some("k-1".into()), None, None, T0);
        let executor = turn_model(&turn, model, None);
        let mut req = TurnRequest::new("desk", "tidy up");
        req.inbound_key = Some("k-1".into());
        let ran = daemon.run_turn_arc(&req, executor);
        assert_eq!(
            server.client().cancel_turn("desk").unwrap()["cancelled"],
            true
        );
        turn.ended(&daemon, completed(&ran));
        let error = ran.unwrap_err().to_string();
        assert!(error.contains("rate limited"), "{error}");
        assert_eq!(
            why_it_ended(daemon.bundle().root()).as_deref(),
            Some(error.as_str())
        );
        assert!(failed_turn(&daemon).unwrap().contains("rate limited"));
        let status = server.client().status().unwrap();
        assert_eq!(status["recent_turn_failures"]["count"], 1, "{status}");
        assert_eq!(status["recent_turn_failures"]["latest"][0]["error"], error);
    }

    #[test]
    fn a_successful_cancelled_outcome_keeps_its_reason_before_api_retirement() {
        struct CancelAfterReply(ControlClient);
        impl ModelExecutor for CancelAfterReply {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> std::result::Result<ModelStream, ModelError> {
                let api = self.0.clone();
                Ok(Box::new(
                    [
                        Ok(ModelEvent::Block(ContentBlock::ToolUse {
                            id: "query".into(),
                            name: "arc_query".into(),
                            input: json!({"kind": "cares"}),
                        })),
                        Ok(ModelEvent::Stop(ouro_core::StopReason::ToolUse)),
                    ]
                    .into_iter()
                    .chain(std::iter::from_fn(move || {
                        assert_eq!(api.cancel_turn("desk").unwrap()["cancelled"], true);
                        None
                    })),
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (_root, _clock, daemon, server) = serve(dir.path());
        let turn = server
            .state
            .turns
            .register("desk", Some("k-1".into()), None, None, T0);
        let model = turn_model(&turn, Arc::new(CancelAfterReply(server.client())), None);
        let mut req = TurnRequest::new("desk", "tidy up");
        req.inbound_key = Some("k-1".into());
        let ran = daemon.run_turn_arc(&req, model);
        assert_eq!(ran.as_ref().unwrap().status, "cancelled");
        assert_eq!(
            why_it_ended(daemon.bundle().root()).as_deref(),
            Some(crate::imessage_health::STOPPED_ON_REQUEST)
        );
        turn.ended(&daemon, completed(&ran));
        assert!(failed_turn(&daemon).is_none());
        let status = server.client().status().unwrap();
        assert_eq!(status["recent_turn_failures"]["count"], 0, "{status}");
    }

    #[test]
    fn cancel_reply_needs_the_whole_body_but_not_a_clean_close() {
        struct Reset;
        impl Read for Reset {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }

        // One byte short is valid JSON, but still an incomplete HTTP reply.
        let body = format!("{}\n", cancellation_body());
        let head = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let wire = format!("{head}{body}");
        for end in [
            0,
            head.len() - 1,
            head.len() + body.len() / 2,
            wire.len() - 1,
            wire.len(),
        ] {
            let sent = &wire.as_bytes()[..end];
            let raw = read_cancellation(sent.chain(Reset));
            let listener = bind_loopback("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let caller =
                ControlClient::new(format!("http://{}", listener.local_addr().unwrap()), "test")
                    .with_turn_timeout(HTTP_IO_TIMEOUT);
            let waiting =
                std::thread::spawn(move || caller.post_message("desk", &json!({"message": "hi"})));
            let mut connected = None;
            until("the cancellation client to connect", || {
                connected = match listener.accept() {
                    Ok((peer, _)) => Some(peer),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
                    Err(e) => panic!("accept: {e}"),
                };
                connected.is_some() || waiting.is_finished()
            });
            let Some(mut peer) = connected else {
                panic!("client never connected: {:?}", waiting.join().unwrap());
            };
            peer.set_nonblocking(false).unwrap();
            peer.set_read_timeout(Some(HTTP_IO_TIMEOUT)).unwrap();
            assert!(
                read_http_request(&mut BufReader::new(PolledStream::new(
                    peer.try_clone().unwrap()
                )))
                .is_ok()
            );
            peer.write_all(sent).unwrap();
            if end < wire.len() {
                peer.shutdown(std::net::Shutdown::Write).unwrap();
            }
            // Keep the full reply's socket open until the caller has returned.
            let result = waiting.join().unwrap().unwrap_err();
            if end == wire.len() {
                assert_eq!(raw.unwrap(), cancellation_body());
                assert_eq!(result, "HTTP 500: turn failed: cancelled");
            } else {
                assert_eq!(raw.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
                assert_eq!(
                    read_cancellation(sent).unwrap_err().kind(),
                    std::io::ErrorKind::UnexpectedEof
                );
                if end < head.len() {
                    assert!(!result.starts_with("HTTP "), "partial header: {result}");
                } else {
                    assert!(
                        result.starts_with("HTTP 500: could not read the daemon's reply: "),
                        "after {end} bytes: {result}"
                    );
                    assert!(!result.contains("turn failed: cancelled"), "{result}");
                }
            }
        }
    }

    #[test]
    fn a_client_takes_back_its_own_turn_while_it_waits_and_nobody_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _clock, daemon, server, _client) = stalled(dir.path());
        let lock = daemon.session_lock("queue");
        let held = super::lock(&lock);
        let api = server.client();
        let waiting = std::thread::spawn(move || {
            let body = json!({"message": "later", "inbound_key": "mine"});
            api.post_message("queue", &body)
        });
        until("the waiting turn", || {
            server.state.turns.steps("queue") == Some(0)
        });
        let body = json!({"inbound_key": "mine"});
        let (_, said) = server
            .client()
            .post("/v1/turns/queue/cancel", &body)
            .unwrap();
        assert_eq!(
            said["summary"],
            "Your message waiting for session `queue` is taken back. Nothing else there was stopped."
        );
        assert!(waiting.join().unwrap().is_err(), "it never ran");
        drop(held);
        let arc = daemon.arc_store().unwrap();
        assert!(arc.list_scheduled_tasks().unwrap().is_empty());
        let ended = arc.turn_attempt("mine").unwrap().unwrap();
        let why = Some(crate::imessage_health::STOPPED_ON_REQUEST);
        assert_eq!(ended.last_error.as_deref(), why);
        // As above: shutting down waits for the task that tells the agent.
        model.go.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_client_takes_back_its_yes_while_it_waits_and_the_tool_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = crate::approval_durability_tests::DeployOnceTool(Arc::clone(&runs));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_tools(Box::new(tool)));
        let model = Arc::new(SyntheticModel);
        let config = ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        };
        let server = ControlServer::start(Arc::clone(&daemon), model, None, config).unwrap();
        let client = server.client();
        let asks = json!({"message": "/tool deploy {}", "trust": "family"});
        let asked = client.post_message("desk", &asks).unwrap();
        let wanted = &asked["approval"];
        let id = wanted["checkpoint_id"].as_str().unwrap().to_string();
        let yes = json!({"digest": wanted["digest"], "approved": true, "trust": "family",
            "session": "desk", "inbound_key": "yes-1"});

        let lock = daemon.session_lock("desk");
        let held = super::lock(&lock);
        let waiting = std::thread::spawn(move || client.decide_approval(&id, &yes));
        until("the waiting yes", || {
            server.state.turns.steps("desk") == Some(0)
        });
        let mine = json!({"inbound_key": "yes-1"});
        let cancel = "/v1/turns/desk/cancel";
        let (_, said) = server.client().post(cancel, &mine).unwrap();
        assert_eq!(said["cancelled"], true, "{said}");
        assert!(waiting.join().unwrap().is_err());
        drop(held);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let store = daemon.arc_store().unwrap();
        assert_eq!(
            store.list_approvals(None).unwrap().len(),
            1,
            "it can still be given"
        );
    }

    /// On 2026-12-27 a watch took the queued one for a turn that had stalled.
    #[test]
    fn a_turn_queued_behind_a_working_one_says_so_and_has_no_progress() {
        let dir = tempfile::tempdir().unwrap();
        let (model, clock, _daemon, server, working) = stalled(dir.path());
        let body = json!({"message": "and then this"}).to_string();
        let mut queued = TcpStream::connect(server.local_addr()).unwrap();
        write!(
            queued,
            "POST /v1/conversations/desk/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}",
            server.bearer_token(),
            body.len()
        )
        .unwrap();
        drop(working);
        let detached = || server.client().status().unwrap()["detached_turns"].clone();
        until("the working turn's client gone", || {
            detached().as_array().unwrap().len() == 1
        });
        assert_eq!(detached()[0]["state"], "running");
        until("the second turn listed", || {
            server.state.turns.listed("desk") == 2
        });
        clock.advance(50 * 60_000);
        drop(queued);
        until("both clients gone", || {
            detached().as_array().unwrap().len() == 2
        });
        let seen = detached();
        assert_eq!(seen[0]["state"], "running", "{seen}");
        assert_eq!(seen[0]["model_steps"], 2);
        assert!(seen[0]["since_progress_ms"].is_number(), "{seen}");
        let waits = &seen[1];
        assert_eq!(waits["state"], "queued", "{seen}");
        assert_eq!(waits["waiting_ms"], 50 * 60_000);
        assert_eq!(waits["waits_for_session"], "desk");
        assert_eq!(waits["model_steps"], 0);
        for left_out in ["since_progress_ms", "running_ms"] {
            assert!(waits.get(left_out).is_none(), "{left_out}: {seen}");
        }
        model.go.store(true, Ordering::SeqCst);
        until("both turns done", || server.state.turns.listed("desk") == 0);
    }

    /// After `ouro-v2 auth` or a lane edit the daemon gives the lane another executor.
    #[test]
    fn a_turn_on_a_replaced_executor_is_still_counted_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _clock, daemon, server, first) = stalled(dir.path());
        model.go.store(true, Ordering::SeqCst);
        until("the first turn done", || {
            server.state.turns.listed("desk") == 0
        });
        drop(first);
        let replaced = daemon.live_lanes().on_outward(Arc::new(Stalls::default()));
        *lock(&daemon.live_lanes) = Arc::new(replaced);
        std::thread::scope(|s| {
            let client = server.client();
            let asked = s.spawn(move || {
                let body = json!({"session": "den", "message": "again"});
                drop(client.post_message("den", &body));
            });
            until("its two model steps", || {
                server.state.turns.steps("den") == Some(2)
            });
            assert!(server.client().cancel_turn("den").is_ok());
            asked.join().unwrap();
        });
    }

    /// It still finishes its last turns then, which ending it as left over would cut off.
    #[cfg(unix)]
    #[test]
    fn a_daemon_asked_to_stop_after_letting_go_is_not_left_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let config = ControlConfig::default();
        let server = ControlServer::start(daemon, Arc::new(SyntheticModel), None, config).unwrap();
        let body = json!({"within_ms": 0, "ends_in_ms": 0});
        let (status, said) = server.client().post("/v1/actions/let_go", &body).unwrap();
        assert_eq!(status, 200, "{said}");
        assert!(server.is_left_over(), "nobody came to stop it");
        server.state.stop.store(true, Ordering::SeqCst);
        assert!(!server.is_left_over(), "it ends by itself");
    }

    #[test]
    fn only_the_turn_that_holds_the_session_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (_model, _clock, _daemon, server, _client) = stalled(dir.path());
        let turns = &server.state.turns;
        let _running = turns.register("s", Some("a".into()), Some("mcp"), None, 0);
        let _approval = turns.register("s", None, None, None, 0);
        let _waiting = turns.register("s", Some("b".into()), Some("mcp"), None, 0);
        let holder = crate::proprioception::steering::Holder {
            key: Some("b".into()),
            token: CancelToken::new(),
            own: Some("mcp".into()),
        };
        assert_eq!(turns.waiting("s", Some(&holder)), 2);
        assert!(turns.stop("s", Which::holding(&holder).unwrap(), 1));
        assert_eq!(turns.waiting("s", None), 2, "the two others wait on");
        assert!(!turns.stop("s", Which::Sent("c"), 1));
    }

    /// Records the latest user message each model call sees, then answers as `SyntheticModel`.
    struct Witness(Mutex<Vec<String>>);

    impl ModelExecutor for Witness {
        fn complete(
            &self,
            request: &ouro_core::ModelRequest,
            cancel: &ouro_core::CancelToken,
        ) -> std::result::Result<ouro_core::ModelStream, ouro_core::ModelError> {
            let said = request
                .messages
                .iter()
                .rev()
                .find(|m| m.role == ouro_core::Role::User)
                .map(|m| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ouro_core::ContentBlock::Text { text, .. } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            lock(&self.0).push(said);
            SyntheticModel.complete(request, cancel)
        }
    }

    #[test]
    fn caller_text_cannot_supply_a_known_sender_or_enter_a_childs_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _, daemon, server) = serve(dir.path());
        fs::create_dir_all(root.join("friends")).unwrap();
        fs::write(
            root.join("friends/relay.json"),
            json!({"id":"relay","name":"Fixture Relay","trustLevel":"family"}).to_string(),
        )
        .unwrap();
        let body = json!({
            "message":"ping", "claimed_name":"Fixture Relay",
            "caller_why":"fixture purpose", "trust":"stranger", "trust_source":"known_sender"
        });
        let Ok(req) = turn_request(&server.state, "fixture", &body) else {
            panic!("the caller's claim should not prevent delivery");
        };
        assert_eq!(req.claimed_name.as_deref(), Some("Fixture Relay"));
        assert_eq!(req.caller_why.as_deref(), Some("fixture purpose"));
        assert_eq!(req.trust, Trust::Stranger);
        assert!(req.trust_source.is_none());
        assert!(req.sender_name.is_none() && req.friend_id.is_none());
        let evidence = daemon.turn_evidence_at(&req, 0, &mut Default::default());
        let turn = ouro_core::turn::TurnConfig::new("b", "s", "outward", "synthetic-1");
        let child = daemon.subagent_turn_config(&req, &turn, &evidence);
        assert!(!child.system.is_empty());
        for block in &child.system {
            assert!(!block.text.contains("Fixture Relay"));
            assert!(!block.text.contains("fixture purpose"));
        }
    }

    #[test]
    fn a_message_names_its_transport_and_sender_and_the_journal_keeps_the_transport() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        write_bundle(&root);
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let witness = Arc::new(Witness(Mutex::new(Vec::new())));
        let server = ControlServer::start(
            Arc::clone(&daemon),
            Arc::clone(&witness) as Arc<dyn ModelExecutor>,
            None,
            ControlConfig {
                write_descriptor: false,
                ..ControlConfig::default()
            },
        )
        .unwrap();
        let reply = server
            .client()
            .post_message(
                "mcp:f-1:abc",
                &json!({
                    "message": "status of the launch?",
                    "trust": "family",
                    "transport": "mcp",
                    "friend_id": "f-1",
                    "sender_name": "Ari",
                    "inbound_key": "mcp-v1:abc:1",
                }),
            )
            .unwrap();
        assert_eq!(reply["status"], "completed", "{reply}");
        let seen = lock(&witness.0).clone();
        let first = seen.first().expect("the model ran");
        assert!(first.contains("sense: mcp"), "{first}");
        assert!(first.contains("sender: Ari (friend_id: f-1)"), "{first}");
        assert!(first.contains("trust: Family"), "{first}");

        let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
        let transport: String = db
            .query_row(
                "SELECT transport FROM inbound_journal WHERE idempotency_key = 'mcp-v1:abc:1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(transport, "mcp");

        server
            .client()
            .post_message(
                "desk",
                &json!({"message": "plain", "inbound_key": "plain-1"}),
            )
            .unwrap();
        let transport: String = db
            .query_row(
                "SELECT transport FROM inbound_journal WHERE idempotency_key = 'plain-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            transport, "cli",
            "a message that names no transport stays cli"
        );
    }
}
