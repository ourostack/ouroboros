//! The AHP server state machine: sessions, chats, subscriptions, turn lifecycle and the bridge
//! to Sense Protocol inbound/outbound. All state lives behind one lock; frames for clients go
//! into each connection's bounded [`Outbox`], so nothing here blocks on a socket.
//! With a state file configured, every change to sessions, chats or finished turns is saved
//! before the lock is released (see `store`).

use crate::envelope::{Attachments, PromptSource, Stager, clean_prompt, inbound_for};
use crate::error::{AhpError, PeerToolError, ServerError, error_response};
use crate::outbox::{Delta, Frame, Outbox};
use crate::util::{CHAT_PREFIX, ROOT, SESSION_PREFIX, iso_timestamp, lock, path_to_uri};
use ahp_types::actions::{ActionEnvelope, ActionOrigin, ChatToolCallConfirmedAction, StateAction};
use ahp_types::commands::{
    DispatchActionParams, Implementation, InitializeParams, InitializeResult, ListSessionsParams,
    ListSessionsResult, ReconnectParams, ReconnectResult, ReconnectSnapshotResult, SubscribeParams,
    SubscribeResult, UnsubscribeParams,
};
use ahp_types::notifications::{SessionAddedParams, SessionRemovedParams};
use ahp_types::state::{
    ChatState, Message, PendingMessageKind, ResponsePart, RootState, SessionActiveClient,
    SessionState, SessionSummary, Snapshot, SnapshotState, ToolCallResult,
};
use ahp_types::version::{SUPPORTED_PROTOCOL_VERSIONS, negotiate_protocol_version};
use ouro_sense_sdk::{
    ComposedUi, ContentBlock, Decision, DeliveryReceipt, InboundParams, OutboundKind,
    OutboundParams, RpcError, UiStyle, code as sense_code, now_ms,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

mod peer_tools;
mod store;
pub use peer_tools::*;

const PRIMARY_SESSION: &str = "ahp-session:/00000000-0000-4000-8000-0000000000a0";
const PRIMARY_CHAT: &str = "ahp-chat:/00000000-0000-4000-8000-0000000000a1";
const LIST_LIMIT_DEFAULT: usize = 100;
const RECEIPT_CAP: usize = 1024;
/// Finished turns a chat keeps (in memory and in the state file); older ones are dropped.
const TURN_HISTORY_CAP: usize = 200;
/// Finished turns a chat snapshot carries; a client pages older ones in with `fetchTurns`.
const SNAPSHOT_TURNS: usize = 50;
/// Turns one `fetchTurns` loads.
const FETCH_PAGE: usize = 50;
/// The internal tool name of the tool call that carries an approval card.
pub const APPROVAL_TOOL: &str = "ouroboros_approval";

pub const STATUS_IDLE: u32 = 1;
pub const STATUS_IN_PROGRESS: u32 = 8;
pub const STATUS_INPUT_NEEDED: u32 = 24;

#[derive(Debug, Clone)]
pub struct HubConfig {
    /// Local paths the primary session works in.
    pub working_directories: Vec<String>,
    /// The agent provider id shown to clients.
    pub provider: String,
    pub server_name: String,
    pub server_version: String,
    /// Where sessions, chats, finished turns and pending messages are saved so a restart keeps
    /// them; `None` keeps them in memory only.
    pub state_file: Option<PathBuf>,
    /// Where files attached to prompts are staged for the host. `None` stages them beside the
    /// state file (see [`HubConfig::staging_root`]).
    pub staging_dir: Option<PathBuf>,
}

impl HubConfig {
    /// The folder attached files are staged in, which the host must read media from:
    /// `staging_dir` when set; else `ahp-staging` beside the state file's `ahp` folder, so the
    /// documented `--state-file <bundle>/state/senses/ahp/state.json` stages in
    /// `<bundle>/state/senses/ahp-staging`; else `ahp-staging` in the state file's folder.
    /// `None` without either, and then attachments are not forwarded.
    pub fn staging_root(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.staging_dir {
            return Some(dir.clone());
        }
        let folder = self.state_file.as_deref()?.parent()?;
        let base = match folder.parent() {
            Some(up) if folder.file_name() == Some(std::ffi::OsStr::new(crate::SENSE_ID)) => up,
            _ => folder,
        };
        Some(base.join("ahp-staging"))
    }
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            working_directories: Vec::new(),
            provider: "ouroboros".into(),
            server_name: "ouroboros-sense-ahp".into(),
            server_version: env!("CARGO_PKG_VERSION").into(),
            state_file: None,
            staging_dir: None,
        }
    }
}

/// One prompt to deliver to the host through the Sense Protocol client.
#[derive(Debug, Clone)]
pub struct InboundJob {
    pub params: InboundParams,
    pub chat: String,
    /// The turn to fail with `chat/error` if delivery cannot succeed. A prompt whose turn has
    /// already ended (a client cancelled it) is not sent.
    pub turn_id: Option<String>,
    /// The id of the steering message this job carries. It stays the chat's pending steering
    /// message until the host acknowledges it, and is not sent once a client removed or
    /// replaced it.
    pub steering: Option<String>,
    /// The id of the pending message that became `turn_id`. It is saved, and sent, until the
    /// host takes it, a client cancels its turn or the chat is told that it failed.
    pub pending: Option<String>,
    /// The approval this job answers. The answer is not sent once its turn ended.
    pub approval: Option<String>,
}

/// Work for the thread that talks to the host, in the order the hub produced it, so a
/// cancel is always handled after the prompt it cancels.
#[derive(Debug, Clone)]
pub enum Delivery {
    /// A prompt or an approval answer for the host.
    Inbound(Box<InboundJob>),
    /// A client cancelled `turn_id`. The host is asked to stop (a Sense Protocol barge-in)
    /// unless the turn is a `prompt` that never reached it.
    Cancel {
        chat: String,
        turn_id: String,
        prompt: bool,
    },
    /// Saving the state file failed (`Some`, with what to tell the operator) or works again.
    Health(Option<String>),
}

struct ConnState {
    outbox: Arc<Outbox>,
    client_id: Option<String>,
    subs: BTreeSet<String>,
}

struct Session {
    uri: String,
    title: String,
    provider: String,
    working_directories: Vec<String>,
    created_at: String,
    modified_at: String,
    chats: Vec<String>,
    default_chat: String,
    active_clients: Vec<SessionActiveClient>,
    primary: bool,
}

struct ActiveTurn {
    id: String,
    started_ms: u64,
    started_at: String,
    message: Value,
    parts: Vec<Value>,
    owner: Option<String>,
    /// Opened only to carry a tool call; closed when the last call finishes.
    ephemeral: bool,
    /// The host finished replying but an input request is still open.
    finishing: bool,
    /// The pending message this turn came from.
    pending_id: Option<String>,
}

/// One choice on an approval card, with the digest the host issued for it.
struct ApprovalOption {
    id: String,
    label: String,
    approve: bool,
    digest: String,
}

/// An approval card shown as a tool call awaiting confirmation.
struct PendingApproval {
    /// The tool call id, which is also the request id the host accepts in the answer.
    request_id: String,
    turn_id: String,
    options: Vec<ApprovalOption>,
    /// A client's choice, until the host takes it. Clients see the card as pending meanwhile.
    answer: Option<(ChatToolCallConfirmedAction, ActionOrigin)>,
    /// How many answers the host refused. Each new answer gets a key of its own, or the host
    /// would take it for the refused one come again.
    refused: u32,
}

pub(crate) struct Waiter {
    pub(crate) tx: Sender<Result<ToolCallResult, PeerToolError>>,
    pub(crate) client_id: String,
    pub(crate) turn_id: String,
    pub(crate) tool: String,
}

struct StreamState {
    turn_id: String,
    part_id: String,
    text: String,
    replaced: u32,
}

#[derive(Clone, Serialize, Deserialize)]
struct QueuedItem {
    id: String,
    message: Message,
    client_id: String,
    /// Its attachments, staged when it arrived.
    attachments: Attachments,
}

/// A steering message the host has not acknowledged yet.
struct PendingSteer {
    item: QueuedItem,
    /// A delivery is queued or under way. False once one failed and the message waits for
    /// the running turn to end (or for a client to send it again).
    sending: bool,
}

pub(crate) struct Chat {
    uri: String,
    title: String,
    modified_at: String,
    turns: Vec<Value>,
    active: Option<ActiveTurn>,
    queued: VecDeque<QueuedItem>,
    /// Pending messages already moved into a turn but not yet accepted by the host.
    inflight: Vec<QueuedItem>,
    /// AHP's single steering slot: the steering message waiting for the host to take it,
    /// which clients see as the chat's `steeringMessage` until then.
    steering: Option<PendingSteer>,
    seen: HashSet<String>,
    /// Index in `turns` of the oldest turn clients have loaded; older ones arrive through
    /// `fetchTurns`.
    loaded_from: usize,
    approvals: Vec<PendingApproval>,
    streams: HashMap<String, StreamState>,
    /// Streams of turns a client cancelled (stream id to the part it was shown in): the
    /// host's later frames for them are acknowledged without being shown.
    dropped: HashMap<String, String>,
    pub(crate) waiters: HashMap<String, Waiter>,
}

impl Chat {
    fn new(uri: String, title: String, modified_at: String) -> Self {
        Chat {
            uri,
            title,
            modified_at,
            turns: Vec::new(),
            active: None,
            queued: VecDeque::new(),
            inflight: Vec::new(),
            steering: None,
            seen: HashSet::new(),
            loaded_from: 0,
            approvals: Vec::new(),
            streams: HashMap::new(),
            dropped: HashMap::new(),
            waiters: HashMap::new(),
        }
    }
}

enum End {
    Complete,
    Cancelled,
    Error(String),
}

pub(crate) struct State {
    cfg: HubConfig,
    stager: Stager,
    seq: u64,
    conns: BTreeMap<u64, ConnState>,
    next_conn: u64,
    sessions: Vec<Session>,
    chats: HashMap<String, Chat>,
    ids: u64,
    paused: bool,
    closed: bool,
    to_host: Option<Sender<Delivery>>,
    receipts: HashMap<String, String>,
    /// The state file, when there is one.
    store: Option<PathBuf>,
    /// Something the state file holds changed since it was last written.
    dirty: bool,
    /// Why the last write of the state file failed, until one succeeds.
    save_error: Option<String>,
    /// Client frames answered with an error or rejected, since start.
    failed_frames: u64,
    /// When the last turn ended (Unix ms), since start.
    last_turn_ms: Option<u64>,
}

/// Reports whether the sense's link to the Ouroboros host is up.
pub type HostProbe = Box<dyn Fn() -> bool + Send + Sync>;

/// Shared AHP server state. Cheap to clone as `Arc<Hub>`.
pub struct Hub {
    pub(crate) state: Mutex<State>,
    host_probe: OnceLock<HostProbe>,
}

/// The locked hub state. Releasing it saves the state file first when anything the file
/// holds changed, so every change is on disk before another thread sees it.
pub(crate) struct Locked<'a>(MutexGuard<'a, State>);

impl Deref for Locked<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        &self.0
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.0
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        self.0.flush();
    }
}

fn parse<T: DeserializeOwned>(v: Value) -> Result<T, AhpError> {
    serde_json::from_value(v).map_err(AhpError::invalid_params)
}

fn typed<T: DeserializeOwned>(v: Value) -> Result<T, AhpError> {
    serde_json::from_value(v).map_err(|e| AhpError::Internal(e.to_string()))
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn markdown_part(id: &str, content: &str) -> Value {
    json!({"kind": "markdown", "id": id, "content": content})
}

fn agent_message(text: &str) -> Value {
    json!({"text": text, "origin": {"kind": "agent"}})
}

enum ChannelKind {
    Root,
    Session,
    Chat,
    Other,
}

fn channel_kind(channel: &str) -> ChannelKind {
    if channel == ROOT {
        ChannelKind::Root
    } else if channel.starts_with(SESSION_PREFIX) {
        ChannelKind::Session
    } else if channel.starts_with(CHAT_PREFIX) {
        ChannelKind::Chat
    } else {
        ChannelKind::Other
    }
}

impl State {
    fn new_id(&mut self) -> String {
        self.ids += 1;
        let ms = now_ms();
        format!(
            "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
            ms & 0xffff_ffff,
            (ms >> 32) & 0xffff,
            self.ids & 0xfff,
            (self.ids >> 12) & 0xfff,
            ms & 0xffff_ffff_ffff
        )
    }

    fn add_session(
        &mut self,
        uri: String,
        chat: String,
        title: &str,
        dirs: Vec<String>,
        primary: bool,
    ) {
        let now = iso_timestamp(now_ms());
        self.chats.insert(
            chat.clone(),
            Chat::new(chat.clone(), title.into(), now.clone()),
        );
        self.dirty = true;
        self.sessions.push(Session {
            uri,
            title: title.into(),
            provider: self.cfg.provider.clone(),
            working_directories: dirs.iter().map(|d| path_to_uri(d)).collect(),
            created_at: now.clone(),
            modified_at: now,
            chats: vec![chat.clone()],
            default_chat: chat,
            active_clients: Vec::new(),
            primary,
        });
    }

    /// Queues `line` for one connection. A connection whose queue is full or closing drops
    /// it; its own thread then hangs up and cleans up through `disconnect`.
    fn send(&mut self, conn_id: u64, line: String) {
        if let Some(c) = self.conns.get(&conn_id) {
            c.outbox.push(Frame::Text(line));
        }
    }

    fn fanout(&mut self, channel: &str, line: &str) {
        for c in self.conns.values().filter(|c| c.subs.contains(channel)) {
            c.outbox.push(Frame::Text(line.to_string()));
        }
    }

    /// Queues a `chat/delta` for every subscriber; deltas still waiting for the same part
    /// merge, so a slow client never holds up the hub or anyone else.
    fn fanout_delta(&mut self, channel: &str, turn_id: &str, part_id: &str, content: &str) {
        for c in self.conns.values().filter(|c| c.subs.contains(channel)) {
            c.outbox.push(Frame::Delta(Delta {
                channel: channel.into(),
                turn_id: turn_id.into(),
                part_id: part_id.into(),
                content: content.into(),
                seq: self.seq,
            }));
        }
    }

    fn envelope(
        &self,
        channel: &str,
        action: StateAction,
        origin: Option<ActionOrigin>,
    ) -> ActionEnvelope {
        ActionEnvelope {
            channel: channel.into(),
            action,
            server_seq: self.seq,
            origin,
            rejection_reason: None,
        }
    }

    /// Validates `action` against the AHP types, stamps the next `serverSeq` and sends the
    /// `action` notification to every subscriber of `channel`.
    pub(crate) fn publish(
        &mut self,
        channel: &str,
        action: Value,
        origin: Option<ActionOrigin>,
    ) -> Option<u64> {
        let action: StateAction = serde_json::from_value(action).ok()?;
        match &action {
            StateAction::Unknown(_) => return None,
            // A part clients cannot recognise would be skipped, and every delta aimed at it lost.
            StateAction::ChatResponsePart(a) if matches!(a.part, ResponsePart::Unknown(_)) => {
                return None;
            }
            _ => {}
        }
        self.seq += 1;
        if let (StateAction::ChatDelta(d), None) = (&action, &origin) {
            let (turn, part, content) = (d.turn_id.clone(), d.part_id.clone(), d.content.clone());
            self.fanout_delta(channel, &turn, &part, &content);
            return Some(self.seq);
        }
        let line = notification_line("action", &self.envelope(channel, action, origin));
        self.fanout(channel, &line);
        Some(self.seq)
    }

    fn reject(
        &mut self,
        conn_id: u64,
        channel: &str,
        action: StateAction,
        origin: ActionOrigin,
        reason: String,
    ) {
        let mut env = self.envelope(channel, action, Some(origin));
        env.rejection_reason = Some(reason);
        let line = notification_line("action", &env);
        self.send(conn_id, line);
    }

    fn notify_root(&mut self, method: &str, params: Value) {
        let line = json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string();
        self.fanout(ROOT, &line);
    }

    fn status_of(&self, chat: &Chat) -> u32 {
        match (&chat.active, chat.approvals.is_empty()) {
            (None, _) => STATUS_IDLE,
            (Some(_), true) => STATUS_IN_PROGRESS,
            (Some(_), false) => STATUS_INPUT_NEEDED,
        }
    }

    fn session_status(&self, s: &Session) -> u32 {
        s.chats
            .iter()
            .filter_map(|c| self.chats.get(c))
            .map(|c| self.status_of(c))
            .max()
            .unwrap_or(STATUS_IDLE)
    }

    fn chat_summary_json(&self, c: &Chat) -> Value {
        json!({"resource": c.uri, "title": c.title, "status": self.status_of(c), "modifiedAt": c.modified_at})
    }

    fn summary(&self, s: &Session) -> Result<SessionSummary, AhpError> {
        let chats: Vec<Value> = s
            .chats
            .iter()
            .filter_map(|c| self.chats.get(c))
            .map(|c| json!({"resource": c.uri, "title": c.title, "status": self.status_of(c)}))
            .collect();
        typed(json!({
            "provider": s.provider,
            "title": s.title,
            "status": self.session_status(s),
            "workingDirectories": s.working_directories,
            "resource": s.uri,
            "createdAt": s.created_at,
            "modifiedAt": s.modified_at,
            "chats": chats,
            "defaultChat": s.default_chat,
        }))
    }

    fn snapshot(&self, channel: &str) -> Result<Snapshot, AhpError> {
        let state = match channel_kind(channel) {
            ChannelKind::Root => {
                let active = self.chats.values().filter(|c| c.active.is_some()).count();
                let root: RootState = typed(json!({
                    "agents": [{
                        "provider": self.cfg.provider,
                        "displayName": "Ouroboros",
                        "description": "A persistent Ouroboros agent",
                        "models": [],
                    }],
                    "activeSessions": active,
                }))?;
                SnapshotState::Root(Box::new(root))
            }
            ChannelKind::Session => {
                let s = self
                    .sessions
                    .iter()
                    .find(|s| s.uri == channel)
                    .ok_or_else(|| AhpError::SessionNotFound(channel.into()))?;
                let chats: Vec<Value> = s
                    .chats
                    .iter()
                    .filter_map(|c| self.chats.get(c))
                    .map(|c| self.chat_summary_json(c))
                    .collect();
                let st: SessionState = typed(json!({
                    "provider": s.provider,
                    "title": s.title,
                    "status": self.session_status(s),
                    "workingDirectories": s.working_directories,
                    "lifecycle": "ready",
                    "activeClients": to_json(&s.active_clients),
                    "chats": chats,
                    "defaultChat": s.default_chat,
                }))?;
                SnapshotState::Session(Box::new(st))
            }
            ChannelKind::Chat => {
                let c = self
                    .chats
                    .get(channel)
                    .ok_or_else(|| AhpError::NotFound(channel.into()))?;
                let mut v = self.chat_summary_json(c);
                if let Some(obj) = v.as_object_mut() {
                    let window = c.turns.get(c.loaded_from..).unwrap_or_default();
                    obj.insert("turns".into(), Value::Array(window.to_vec()));
                    if let Some(cursor) = turns_cursor(c) {
                        obj.insert("turnsNextCursor".into(), json!(cursor));
                    }
                    if let Some(a) = &c.active {
                        obj.insert(
                            "activeTurn".into(),
                            json!({"id": a.id, "startedAt": a.started_at, "message": a.message, "responseParts": a.parts}),
                        );
                    }
                    if !c.queued.is_empty() {
                        let q: Vec<Value> = c
                            .queued
                            .iter()
                            .map(|i| json!({"id": i.id, "message": to_json(&i.message)}))
                            .collect();
                        obj.insert("queuedMessages".into(), Value::Array(q));
                    }
                    if let Some(s) = &c.steering {
                        obj.insert(
                            "steeringMessage".into(),
                            json!({"id": s.item.id, "message": to_json(&s.item.message)}),
                        );
                    }
                }
                let st: ChatState = typed(v)?;
                SnapshotState::Chat(Box::new(st))
            }
            ChannelKind::Other => return Err(AhpError::NotFound(channel.into())),
        };
        Ok(Snapshot {
            resource: channel.into(),
            state,
            from_seq: i64::try_from(self.seq).unwrap_or(i64::MAX),
        })
    }

    fn deliver(&self, job: InboundJob) -> bool {
        self.send_to_host(Delivery::Inbound(Box::new(job)))
    }

    fn send_to_host(&self, work: Delivery) -> bool {
        self.to_host
            .as_ref()
            .is_some_and(|tx| tx.send(work).is_ok())
    }

    /// A client stopped the chat's open turn: it ends as cancelled, the rest of any stream
    /// the host had started for it is dropped on arrival, and the host is asked to stop it.
    fn stop_turn(&mut self, chat_uri: &str, origin: Option<ActionOrigin>, err: PeerToolError) {
        let Some(chat) = self.chats.get_mut(chat_uri) else {
            return;
        };
        let Some((turn_id, prompt)) = chat
            .active
            .as_ref()
            .map(|t| (t.id.clone(), t.owner.is_some()))
        else {
            return;
        };
        if let Some(id) = chat
            .active
            .as_ref()
            .and_then(|turn| turn.pending_id.as_deref())
        {
            chat.inflight.retain(|item| item.id != id);
            self.dirty = true;
        }
        let streams: Vec<String> = chat
            .streams
            .iter()
            .filter(|(_, s)| s.turn_id == turn_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in streams {
            if let Some(s) = chat.streams.remove(&id) {
                chat.dropped.insert(id, s.part_id);
            }
        }
        // Ending the turn can deliver the next prompt; cancel before it replaces this one.
        self.send_to_host(Delivery::Cancel {
            chat: chat_uri.into(),
            turn_id,
            prompt,
        });
        self.end_turn(chat_uri, End::Cancelled, origin, err);
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_turn(
        &mut self,
        chat_uri: &str,
        turn_id: &str,
        started_at: &str,
        message: Value,
        origin: Option<ActionOrigin>,
        queued_id: Option<&str>,
        owner: Option<String>,
        ephemeral: bool,
    ) {
        let Some(chat) = self.chats.get_mut(chat_uri) else {
            return;
        };
        chat.seen.insert(turn_id.into());
        chat.active = Some(ActiveTurn {
            id: turn_id.into(),
            started_ms: now_ms(),
            started_at: started_at.into(),
            message: message.clone(),
            parts: Vec::new(),
            owner,
            ephemeral,
            finishing: false,
            pending_id: queued_id.map(str::to_string),
        });
        self.dirty = true;
        let mut action = json!({"type": "chat/turnStarted", "turnId": turn_id, "startedAt": started_at, "message": message});
        if let (Some(id), Some(obj)) = (queued_id, action.as_object_mut()) {
            obj.insert("queuedMessageId".into(), json!(id));
        }
        self.publish(chat_uri, action, origin);
    }

    /// The chat's active turn id, opening an agent-origin turn for host-initiated output.
    fn ensure_turn(&mut self, chat_uri: &str) -> Option<String> {
        if let Some(active) = self.chats.get_mut(chat_uri)?.active.as_mut() {
            active.ephemeral = false;
            return Some(active.id.clone());
        }
        let id = self.new_id();
        let now = iso_timestamp(now_ms());
        self.begin_turn(
            chat_uri,
            &id,
            &now,
            agent_message(""),
            None,
            None,
            None,
            false,
        );
        Some(id)
    }

    fn end_turn(
        &mut self,
        chat_uri: &str,
        end: End,
        origin: Option<ActionOrigin>,
        waiter_err: PeerToolError,
    ) {
        let Some(chat) = self.chats.get_mut(chat_uri) else {
            return;
        };
        let Some(turn) = chat.active.take() else {
            return;
        };
        let duration = i64::try_from(now_ms().saturating_sub(turn.started_ms)).unwrap_or(i64::MAX);
        let mut parts = turn.parts;
        let (state, action) = match end {
            End::Complete => (
                "complete",
                json!({"type": "chat/turnComplete", "turnId": turn.id, "duration": duration}),
            ),
            End::Cancelled => (
                "cancelled",
                json!({"type": "chat/turnCancelled", "turnId": turn.id, "duration": duration}),
            ),
            End::Error(message) => {
                let error = json!({"errorType": "ouroboros", "message": message});
                parts.push(json!({"kind": "error", "error": error}));
                (
                    "error",
                    json!({"type": "chat/error", "turnId": turn.id, "duration": duration, "part": {"error": error}}),
                )
            }
        };
        chat.turns.push(json!({
            "id": turn.id,
            "startedAt": turn.started_at,
            "duration": duration,
            "message": turn.message,
            "responseParts": parts,
            "state": state,
        }));
        let excess = chat.turns.len().saturating_sub(TURN_HISTORY_CAP);
        chat.turns.drain(..excess);
        chat.loaded_from = chat.loaded_from.saturating_sub(excess);
        chat.modified_at = iso_timestamp(now_ms());
        chat.approvals.clear();
        self.last_turn_ms = Some(now_ms());
        for (_, w) in chat.waiters.drain() {
            let _ = w.tx.send(Err(waiter_err.clone()));
        }
        self.dirty = true;
        self.publish(chat_uri, action, origin);
        self.start_next_queued(chat_uri);
    }

    /// Starts the chat's next pending message as a turn when no turn runs. A steering message
    /// the host never took goes first, since it was meant for the turn that just ended; one
    /// still being sent waits for the host's answer.
    fn start_next_queued(&mut self, chat_uri: &str) {
        if self.closed || self.paused {
            return;
        }
        let next = match self.chats.get_mut(chat_uri) {
            Some(c) if c.active.is_none() => {
                if c.steering.as_ref().is_some_and(|s| !s.sending) {
                    c.steering
                        .take()
                        .map(|s| (s.item, PendingMessageKind::Steering))
                } else {
                    c.queued
                        .pop_front()
                        .map(|item| (item, PendingMessageKind::Queued))
                }
            }
            _ => None,
        };
        if let Some((item, kind)) = next {
            self.consume_pending(chat_uri, item, kind);
        }
    }

    fn consume_pending(&mut self, chat_uri: &str, item: QueuedItem, kind: PendingMessageKind) {
        let kind_name = if matches!(kind, PendingMessageKind::Steering) {
            "steering"
        } else {
            "queued"
        };
        if let Some(chat) = self.chats.get_mut(chat_uri) {
            chat.inflight.push(item.clone());
        }
        self.dirty = true;
        self.flush();
        self.publish(
            chat_uri,
            json!({"type": "chat/pendingMessageRemoved", "kind": kind_name, "id": item.id}),
            None,
        );
        let turn_id = self.new_id();
        let started = iso_timestamp(now_ms());
        self.begin_turn(
            chat_uri,
            &turn_id,
            &started,
            to_json(&item.message),
            None,
            Some(&item.id),
            Some(item.client_id.clone()),
            false,
        );
        let params = inbound_for(
            &PromptSource {
                chat: chat_uri,
                client_id: &item.client_id,
                client_seq: None,
                item_id: &item.id,
                pending: true,
                steer: false,
                sent_at: now_ms(),
            },
            &item.message,
            &item.attachments,
        );
        self.deliver(InboundJob {
            params,
            chat: chat_uri.into(),
            turn_id: Some(turn_id),
            steering: None,
            pending: Some(item.id),
            approval: None,
        });
    }

    /// Hands a steering message to the host to add to the running turn
    /// (`transport_meta.mode = "steer"`), so it reaches the turn before its next step instead
    /// of waiting for a turn of its own. It becomes the chat's pending steering message,
    /// replacing any earlier one as AHP's single steering slot does, and stays pending until
    /// the host acknowledges it (see [`Hub::steering_delivered`]).
    fn steer(&mut self, chat_uri: &str, item: QueuedItem) {
        let params = inbound_for(
            &PromptSource {
                chat: chat_uri,
                client_id: &item.client_id,
                client_seq: None,
                item_id: &item.id,
                pending: true,
                steer: true,
                sent_at: now_ms(),
            },
            &item.message,
            &item.attachments,
        );
        let id = item.id.clone();
        if let Some(chat) = self.chats.get_mut(chat_uri) {
            chat.steering = Some(PendingSteer {
                item,
                sending: true,
            });
        }
        self.dirty = true;
        self.flush();
        self.deliver(InboundJob {
            params,
            chat: chat_uri.into(),
            turn_id: None,
            steering: Some(id),
            pending: None,
            approval: None,
        });
    }

    /// Tells the running turn `turn_id` that steering message `id` did not reach the host, as
    /// a `systemNotification` part (a status line that leaves the turn running) whose
    /// `_meta["ouro.steering"]` names the message, the reason and whether it is still pending.
    fn note_steering(
        &mut self,
        chat_uri: &str,
        turn_id: &str,
        id: &str,
        message: &Message,
        failure: &str,
    ) {
        let pending = self
            .chats
            .get(chat_uri)
            .and_then(|c| c.steering.as_ref())
            .is_some_and(|s| s.item.id == id);
        let quoted = match excerpt(&clean_prompt(message).text) {
            words if words.is_empty() => String::new(),
            words => format!(" \"{words}\""),
        };
        let content = if pending {
            format!(
                "Your steering message{quoted} has not reached Ouroboros yet ({failure}). It \
                 stays pending and runs as soon as this turn ends."
            )
        } else {
            format!(
                "Ouroboros refused your steering message{quoted} ({failure}), so it was not \
                 added to this turn."
            )
        };
        let steering = json!({"id": id, "pending": pending, "reason": failure});
        self.push_part(
            chat_uri,
            turn_id,
            json!({"kind": "systemNotification", "content": content,
                "_meta": {"ouro.steering": steering}}),
        );
    }

    fn push_part(&mut self, chat_uri: &str, turn_id: &str, part: Value) {
        self.push_part_with(chat_uri, turn_id, part, None);
    }

    /// Appends `part` to the open turn; `meta` rides on the action as AHP `_meta`.
    fn push_part_with(&mut self, chat_uri: &str, turn_id: &str, part: Value, meta: Option<Value>) {
        if let Some(a) = self.chats.get_mut(chat_uri).and_then(|c| c.active.as_mut()) {
            a.parts.push(part.clone());
        }
        let mut action = json!({"type": "chat/responsePart", "turnId": turn_id, "part": part});
        if let Some(meta) = meta {
            merge(&mut action, json!({"_meta": meta}));
        }
        self.publish(chat_uri, action, None);
    }

    fn append_text(&mut self, chat_uri: &str, part_id: &str, delta: &str) {
        let Some(chat) = self.chats.get_mut(chat_uri) else {
            return;
        };
        let Some(active) = chat.active.as_mut() else {
            return;
        };
        let turn_id = active.id.clone();
        if let Some(part) = active.parts.iter_mut().find(|p| p["id"] == part_id)
            && let Some(Value::String(content)) = part.get_mut("content")
        {
            content.push_str(delta);
        }
        self.publish(
            chat_uri,
            json!({"type": "chat/delta", "turnId": turn_id, "partId": part_id, "content": delta}),
            None,
        );
    }

    /// Streams `text` (the full text so far) for `stream_id`: new part, appended suffix, or a
    /// replacement part when the text is not an extension. A final text that is already the
    /// end of what was streamed (the reply after the narration around its tool calls) adds
    /// nothing.
    fn stream_text(&mut self, chat_uri: &str, stream_id: &str, text: &str) -> Option<String> {
        let turn_id = self.ensure_turn(chat_uri)?;
        let existing = self
            .chats
            .get(chat_uri)?
            .streams
            .get(stream_id)
            .filter(|s| s.turn_id == turn_id)
            .map(|s| (s.part_id.clone(), s.text.clone(), s.replaced));
        let (part_id, delta, replaced) = match existing {
            None => {
                let part_id = format!("{stream_id}-p0");
                self.push_part(chat_uri, &turn_id, markdown_part(&part_id, ""));
                (part_id, Some(text.to_string()), 0)
            }
            Some((part_id, old, replaced)) if text.starts_with(&old) => {
                (part_id, Some(text[old.len()..].to_string()), replaced)
            }
            Some((part_id, old, _))
                if !text.trim().is_empty() && old.trim_end().ends_with(text.trim_end()) =>
            {
                // The stream keeps the text the client shows, for comparing later frames.
                return Some(part_id);
            }
            Some((old_part, _, replaced)) => {
                let replaced = replaced + 1;
                let part_id = format!("{stream_id}-p{replaced}");
                let part = markdown_part(&part_id, text);
                let meta = json!({"ouro.replaces": old_part});
                self.push_part_with(chat_uri, &turn_id, part, Some(meta));
                (part_id, None, replaced)
            }
        };
        if let Some(d) = delta.filter(|d| !d.is_empty()) {
            self.append_text(chat_uri, &part_id, &d);
        }
        self.chats.get_mut(chat_uri)?.streams.insert(
            stream_id.into(),
            StreamState {
                turn_id,
                part_id: part_id.clone(),
                text: text.into(),
                replaced,
            },
        );
        Some(part_id)
    }

    /// Ends the turn unless an input request keeps it open.
    fn finish_or_wait(&mut self, chat_uri: &str) {
        let waiting = self
            .chats
            .get(chat_uri)
            .is_some_and(|c| !c.approvals.is_empty());
        if waiting {
            if let Some(a) = self.chats.get_mut(chat_uri).and_then(|c| c.active.as_mut()) {
                a.finishing = true;
            }
        } else {
            self.end_turn(chat_uri, End::Complete, None, PeerToolError::ShuttingDown);
        }
    }

    /// Shows an approval card as a tool call awaiting confirmation. Each card action that
    /// carries a digest becomes a confirmation option and keeps that exact digest, so the
    /// client's choice goes back to the host unchanged. False when the card has no approval.
    fn request_approval(&mut self, chat_uri: &str, key: &str, ui: &ComposedUi) -> bool {
        let options: Vec<ApprovalOption> = ui
            .actions
            .iter()
            .filter_map(|a| {
                let digest = a.approval_digest.clone().filter(|d| !d.is_empty())?;
                Some(ApprovalOption {
                    id: a.id.clone(),
                    label: a.label.clone(),
                    approve: a.style != UiStyle::Destructive,
                    digest,
                })
            })
            .collect();
        if options.is_empty() {
            return false;
        }
        let Some(turn_id) = self.ensure_turn(chat_uri) else {
            return false;
        };
        let request_id = format!("approval-{key}");
        let mut message = ui.body.trim().to_string();
        for f in &ui.facts {
            message.push_str(&format!("\n- {}: {}", f.label, f.value));
        }
        let message = match message.trim() {
            "" => ui.title.clone(),
            m => m.to_string(),
        };
        let choices: Vec<Value> = options.iter().map(ApprovalOption::to_json).collect();
        let base = json!({"toolCallId": request_id, "toolName": APPROVAL_TOOL,
            "displayName": ui.title, "invocationMessage": message});
        self.publish(
            chat_uri,
            json!({"type": "chat/toolCallStart", "turnId": turn_id, "toolCallId": request_id,
                "toolName": APPROVAL_TOOL, "displayName": ui.title}),
            None,
        );
        self.publish(
            chat_uri,
            json!({"type": "chat/toolCallReady", "turnId": turn_id, "toolCallId": request_id,
                "invocationMessage": message, "confirmationTitle": ui.title, "options": choices}),
            None,
        );
        let mut part = base;
        merge(
            &mut part,
            json!({"status": "pending-confirmation", "confirmationTitle": ui.title, "options": choices}),
        );
        self.set_tool_part(chat_uri, &request_id, part);
        if let Some(chat) = self.chats.get_mut(chat_uri) {
            chat.approvals.push(PendingApproval {
                request_id,
                turn_id,
                options,
                answer: None,
                refused: 0,
            });
        }
        true
    }

    /// Records a tool call's latest state in the open turn, so snapshots and the saved turn
    /// show it as clients see it.
    fn set_tool_part(&mut self, chat_uri: &str, tool_call_id: &str, tool_call: Value) {
        let Some(active) = self.chats.get_mut(chat_uri).and_then(|c| c.active.as_mut()) else {
            return;
        };
        let part = json!({"kind": "toolCall", "toolCall": tool_call});
        match active
            .parts
            .iter_mut()
            .find(|p| p["toolCall"]["toolCallId"] == tool_call_id)
        {
            Some(existing) => *existing = part,
            None => active.parts.push(part),
        }
        self.dirty = true;
    }

    /// The tool call part recorded for `tool_call_id` in the open turn.
    fn tool_part(&self, chat_uri: &str, tool_call_id: &str) -> Option<Value> {
        self.chats
            .get(chat_uri)?
            .active
            .as_ref()?
            .parts
            .iter()
            .find(|p| p["toolCall"]["toolCallId"] == tool_call_id)
            .map(|p| p["toolCall"].clone())
    }

    fn outbound(&mut self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let chat_uri = p.conversation_id.clone();
        if !self.chats.contains_key(&chat_uri) {
            return Err(RpcError::new(
                sense_code::TERMINAL,
                format!("unknown AHP conversation {chat_uri}"),
            ));
        }
        if let Some(id) = self.receipts.get(&p.idempotency_key) {
            return Ok(DeliveryReceipt {
                external_message_id: id.clone(),
                delivered_at: now_ms(),
                other_message_ids: vec![],
            });
        }
        let approval = p.composed_ui.as_ref().filter(|ui| {
            ui.actions
                .iter()
                .any(|a| a.approval_digest.as_deref().is_some_and(|d| !d.is_empty()))
        });
        let streamed = !matches!(p.kind, OutboundKind::Message);
        let sid = p
            .stream_id
            .clone()
            .unwrap_or_else(|| p.idempotency_key.clone());
        let dropped = match self.chats.get_mut(&chat_uri) {
            Some(c) if streamed && approval.is_some() => {
                // An approval request is never hidden: something still waits on the answer.
                c.dropped.remove(&sid);
                None
            }
            Some(c) if streamed && matches!(p.kind, OutboundKind::StreamFinal) => {
                c.dropped.remove(&sid)
            }
            Some(c) if streamed => c.dropped.get(&sid).cloned(),
            _ => None,
        };
        if let Some(part_id) = dropped {
            // The rest of a stream whose turn a client cancelled: acknowledged, not shown.
            if matches!(p.kind, OutboundKind::StreamFinal) {
                self.remember_receipt(p.idempotency_key, part_id.clone());
            }
            return Ok(DeliveryReceipt {
                external_message_id: part_id,
                delivered_at: now_ms(),
                other_message_ids: vec![],
            });
        }
        let external = if let Some(ui) = approval {
            // The card is shown as a tool call awaiting confirmation. The outbound text is the
            // host's plain-text copy of the card for transports without cards, so it is not
            // shown, and a stream keeps the text it already showed.
            self.request_approval(&chat_uri, &p.idempotency_key, ui);
            format!("approval-{}", p.idempotency_key)
        } else {
            let body = match (p.text.is_empty(), p.composed_ui.as_ref()) {
                (true, Some(ui)) => card_markdown(ui),
                _ => p.text.clone(),
            };
            match p.kind {
                OutboundKind::Message => {
                    let turn = self.ensure_turn(&chat_uri).ok_or_else(internal_rpc)?;
                    let part_id = format!("msg-{}", self.ids + 1);
                    self.ids += 1;
                    if !body.is_empty() {
                        self.push_part(&chat_uri, &turn, markdown_part(&part_id, &body));
                    }
                    part_id
                }
                OutboundKind::StreamStart
                | OutboundKind::StreamUpdate
                | OutboundKind::StreamFinal => self
                    .stream_text(&chat_uri, &sid, &body)
                    .ok_or_else(internal_rpc)?,
            }
        };
        match p.kind {
            OutboundKind::StreamStart | OutboundKind::StreamUpdate => {}
            OutboundKind::Message => self.finish_or_wait(&chat_uri),
            OutboundKind::StreamFinal => {
                if let Some(c) = self.chats.get_mut(&chat_uri) {
                    c.streams.remove(&sid);
                }
                self.finish_or_wait(&chat_uri);
            }
        }
        if matches!(p.kind, OutboundKind::Message | OutboundKind::StreamFinal) {
            self.remember_receipt(p.idempotency_key, external.clone());
        }
        Ok(DeliveryReceipt {
            external_message_id: external,
            delivered_at: now_ms(),
            other_message_ids: vec![],
        })
    }

    /// Records a finished outbound so a host retry of it is acknowledged, not shown twice.
    fn remember_receipt(&mut self, key: String, external: String) {
        if self.receipts.len() >= RECEIPT_CAP {
            self.receipts.clear();
        }
        self.receipts.insert(key, external);
        self.dirty = true;
    }
}

fn internal_rpc() -> RpcError {
    RpcError::new(sense_code::TERMINAL, "chat is gone")
}

/// A card without approval actions, as markdown.
fn card_markdown(ui: &ComposedUi) -> String {
    let mut s = format!("**{}**", ui.title);
    if !ui.body.is_empty() {
        s.push_str(&format!("\n\n{}", ui.body));
    }
    for f in &ui.facts {
        s.push_str(&format!("\n- {}: {}", f.label, f.value));
    }
    s
}

/// The longest excerpt of a message quoted back to its sender, in characters.
const EXCERPT_CHARS: usize = 80;

/// The start of `text` on one line, for quoting a message back to the person who sent it.
fn excerpt(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= EXCERPT_CHARS {
        return line;
    }
    let cut: String = line.chars().take(EXCERPT_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// Copies `extra`'s fields into `target` (both JSON objects).
fn merge(target: &mut Value, extra: Value) {
    if let (Some(t), Value::Object(e)) = (target.as_object_mut(), extra) {
        t.extend(e);
    }
}

/// The cursor naming the oldest turn clients have loaded, when older ones remain.
fn turns_cursor(chat: &Chat) -> Option<String> {
    if chat.loaded_from == 0 {
        return None;
    }
    chat.turns
        .get(chat.loaded_from)
        .and_then(|t| t["id"].as_str())
        .map(|id| format!("before:{id}"))
}

impl ApprovalOption {
    fn to_json(&self) -> Value {
        let kind = if self.approve { "approve" } else { "deny" };
        json!({"id": self.id, "label": self.label, "kind": kind})
    }
}

fn notification_line(method: &str, params: &impl serde::Serialize) -> String {
    json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string()
}

fn result_line(id: &Value, result: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

impl Hub {
    /// Creates the hub with its one persistent primary session, "Ouroboros", plus every
    /// session the state file saved. A state file that cannot be read, does not parse or
    /// cannot be written stops the sense here, before any client is answered.
    pub fn open(cfg: HubConfig, to_host: Sender<Delivery>) -> Result<Arc<Hub>, ServerError> {
        let dirs = cfg.working_directories.clone();
        let store = cfg.state_file.clone();
        let stager = Stager::new(cfg.staging_root());
        let mut state = State {
            cfg,
            stager,
            seq: 0,
            conns: BTreeMap::new(),
            next_conn: 1,
            sessions: Vec::new(),
            chats: HashMap::new(),
            ids: 0,
            paused: false,
            closed: false,
            to_host: Some(to_host),
            receipts: HashMap::new(),
            store: None,
            dirty: false,
            save_error: None,
            failed_frames: 0,
            last_turn_ms: None,
        };
        state.add_session(
            PRIMARY_SESSION.into(),
            PRIMARY_CHAT.into(),
            "Ouroboros",
            dirs,
            true,
        );
        if let Some(path) = store {
            if let Some(saved) = store::load(&path).map_err(ServerError::State)? {
                state.restore(saved).map_err(|e| {
                    ServerError::State(format!("AHP state file {}: {e}", path.display()))
                })?;
            }
            store::save(&path, &state).map_err(ServerError::State)?;
            state.store = Some(path);
        }
        state.dirty = false;
        let chats: Vec<String> = state.chats.keys().cloned().collect();
        for chat in chats {
            state.start_next_queued(&chat);
        }
        Ok(Arc::new(Hub {
            state: Mutex::new(state),
            host_probe: OnceLock::new(),
        }))
    }

    pub(crate) fn lock(&self) -> Locked<'_> {
        Locked(lock(&self.state))
    }

    /// Whether `turn_id` is still the chat's open turn.
    pub fn is_turn_open(&self, chat: &str, turn_id: &str) -> bool {
        self.lock()
            .chats
            .get(chat)
            .and_then(|c| c.active.as_ref())
            .is_some_and(|a| a.id == turn_id)
    }

    pub fn primary_session_uri(&self) -> &'static str {
        PRIMARY_SESSION
    }

    pub fn primary_chat_uri(&self) -> &'static str {
        PRIMARY_CHAT
    }

    pub(crate) fn register_conn(&self, outbox: Arc<Outbox>) -> u64 {
        let mut st = self.lock();
        let id = st.next_conn;
        st.next_conn += 1;
        if st.closed {
            outbox.close();
        }
        st.conns.insert(
            id,
            ConnState {
                outbox,
                client_id: None,
                subs: BTreeSet::new(),
            },
        );
        id
    }

    /// Sets how health checks learn whether the link to the Ouroboros host is up. Without
    /// one, the link counts as down.
    pub fn set_host_probe(&self, probe: HostProbe) {
        let _ = self.host_probe.set(probe);
    }

    /// The health report served at `GET /health`, and whether it is healthy: the link to the
    /// host is up, the state file saves and the sense is not shutting down. No client being
    /// connected is not a problem.
    pub fn health(&self) -> (bool, Value) {
        let host_connected = self.host_probe.get().is_some_and(|probe| probe());
        let st = self.lock();
        let problem = if st.closed {
            Some("the AHP sense is shutting down".to_string())
        } else if !host_connected {
            Some("not connected to the Ouroboros host".to_string())
        } else {
            st.save_error.clone()
        };
        let clients = st.conns.values().filter(|c| c.client_id.is_some()).count();
        let active = st.chats.values().filter(|c| c.active.is_some()).count();
        let ok = problem.is_none();
        let report = json!({
            "ok": ok,
            "connected": clients > 0,
            "clients": clients,
            "host_connected": host_connected,
            "active_sessions": active,
            "last_turn_ms": st.last_turn_ms,
            "failed_frames": st.failed_frames,
            "paused": st.paused,
            "problem": problem,
        });
        (ok, report)
    }

    /// Cleans up after a closed connection: its client tools disappear, tool calls it owned
    /// fail, and turns only it was watching are cancelled so none is left unterminated, unless
    /// the turn waits on an approval a returning client can still answer.
    pub(crate) fn disconnect(&self, conn_id: u64) {
        let mut st = self.lock();
        let Some(conn) = st.conns.remove(&conn_id) else {
            return;
        };
        let Some(client_id) = conn.client_id else {
            return;
        };
        let still_connected = st
            .conns
            .values()
            .any(|c| c.client_id.as_deref() == Some(client_id.as_str()));
        let session_uris: Vec<String> = st.sessions.iter().map(|s| s.uri.clone()).collect();
        if !still_connected {
            for uri in session_uris {
                let had = st
                    .sessions
                    .iter_mut()
                    .find(|s| s.uri == uri)
                    .is_some_and(|s| {
                        let before = s.active_clients.len();
                        s.active_clients.retain(|c| c.client_id != client_id);
                        s.active_clients.len() != before
                    });
                if had {
                    st.publish(
                        &uri,
                        json!({"type": "session/activeClientRemoved", "clientId": client_id}),
                        None,
                    );
                }
            }
        }
        let chat_uris: Vec<String> = st.chats.keys().cloned().collect();
        for uri in chat_uris {
            let watched = st.conns.values().any(|c| c.subs.contains(&uri));
            let mut cancel = false;
            if let Some(chat) = st.chats.get_mut(&uri) {
                let owned: Vec<String> = chat
                    .waiters
                    .iter()
                    .filter(|(_, w)| w.client_id == client_id)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in owned {
                    if let Some(w) = chat.waiters.remove(&id) {
                        let tool = w.tool.clone();
                        let _ = w.tx.send(Err(PeerToolError::ClientDisconnected { tool }));
                    }
                }
                if let Some(a) = &chat.active {
                    let orphan_tool_turn = a.ephemeral && chat.waiters.is_empty();
                    // A turn waiting on an approval stays: a client that reconnects can still
                    // answer it, and nothing runs meanwhile.
                    let orphan_prompt = a.owner.as_deref() == Some(client_id.as_str())
                        && !watched
                        && chat.approvals.is_empty();
                    cancel = orphan_tool_turn || orphan_prompt;
                }
            }
            if cancel {
                st.end_turn(
                    &uri,
                    End::Cancelled,
                    None,
                    PeerToolError::ClientDisconnected {
                        tool: String::new(),
                    },
                );
            }
        }
    }

    /// Pauses or resumes the sense. A resume starts the next pending message in each chat whose
    /// turn ended during the pause.
    pub fn set_paused(&self, paused: bool) {
        let mut st = self.lock();
        st.paused = paused;
        if !paused {
            let chats: Vec<String> = st.chats.keys().cloned().collect();
            for chat in &chats {
                st.start_next_queued(chat);
            }
        }
    }

    pub fn is_paused(&self) -> bool {
        self.lock().paused
    }

    /// Terminates every open turn, fails pending tool calls and hangs up on every client.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        st.closed = true;
        let chat_uris: Vec<String> = st.chats.keys().cloned().collect();
        for uri in chat_uris {
            st.end_turn(&uri, End::Cancelled, None, PeerToolError::ShuttingDown);
        }
        for conn in st.conns.values() {
            conn.outbox.close();
        }
        st.to_host = None;
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Records a spawned task/sub-agent session and announces it to root subscribers.
    pub fn register_session(&self, title: &str, working_directories: &[String]) -> String {
        let mut st = self.lock();
        let sid = st.new_id();
        let cid = st.new_id();
        let uri = format!("{SESSION_PREFIX}{sid}");
        st.add_session(
            uri.clone(),
            format!("{CHAT_PREFIX}{cid}"),
            title,
            working_directories.to_vec(),
            false,
        );
        st.announce_session(&uri);
        uri
    }

    /// A text frame from a connection.
    pub(crate) fn handle_text(&self, conn_id: u64, text: &str) {
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                self.reply_raw(
                    conn_id,
                    error_response(&Value::Null, &AhpError::Parse(e.to_string())),
                );
                self.lock().failed_frames += 1;
                return;
            }
        };
        let Some(obj) = value.as_object() else {
            let err = AhpError::InvalidRequest("a frame must be a JSON object".into());
            self.reply_raw(conn_id, error_response(&Value::Null, &err));
            self.lock().failed_frames += 1;
            return;
        };
        let id = obj.get("id").filter(|v| !v.is_null()).cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if id.is_some() && !obj.contains_key("result") && !obj.contains_key("error") {
                let err = AhpError::InvalidRequest("missing method".into());
                self.reply_raw(conn_id, error_response(&id.unwrap_or(Value::Null), &err));
                self.lock().failed_frames += 1;
            }
            return;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let outcome = self.route(conn_id, method, params, id.is_some());
        if outcome.is_err() {
            self.lock().failed_frames += 1;
        }
        if let Some(id) = id {
            let line = match &outcome {
                Ok(v) => result_line(&id, v),
                Err(e) => error_response(&id, e),
            };
            self.reply_raw(conn_id, line);
        }
    }

    fn reply_raw(&self, conn_id: u64, line: String) {
        self.lock().send(conn_id, line);
    }

    fn route(
        &self,
        conn_id: u64,
        method: &str,
        params: Value,
        is_request: bool,
    ) -> Result<Value, AhpError> {
        match method {
            "ping" => return Ok(json!({})),
            "initialize" => return self.initialize(conn_id, params),
            "reconnect" => return self.reconnect(conn_id, params),
            _ => {}
        }
        let initialized = self
            .lock()
            .conns
            .get(&conn_id)
            .is_some_and(|c| c.client_id.is_some());
        if !initialized {
            return Err(AhpError::InvalidRequest(
                "`initialize` must be the first message on a connection".into(),
            ));
        }
        match method {
            "listSessions" => self.list_sessions(params),
            "subscribe" => self.subscribe(conn_id, params),
            "unsubscribe" => {
                let p: UnsubscribeParams = parse(params)?;
                if let Some(c) = self.lock().conns.get_mut(&conn_id) {
                    c.subs.remove(&p.channel);
                }
                Ok(json!({}))
            }
            "dispatchAction" => self.dispatch_action(conn_id, params, is_request),
            "disposeSession" => self.dispose_session(params),
            "fetchTurns" => self.fetch_turns(params),
            "createSession" | "createChat" => Err(AhpError::PermissionDenied(
                "sessions are created by Ouroboros, not by clients".into(),
            )),
            other => Err(AhpError::MethodNotFound(other.into())),
        }
    }

    fn initialize(&self, conn_id: u64, params: Value) -> Result<Value, AhpError> {
        let p: InitializeParams = parse(params)?;
        if p.channel != ROOT {
            return Err(AhpError::InvalidParams(
                "initialize targets ahp-root://".into(),
            ));
        }
        if p.client_id.trim().is_empty() {
            return Err(AhpError::InvalidParams("clientId must not be empty".into()));
        }
        let version = match negotiate_protocol_version(&p.protocol_versions) {
            Err(e) => return Err(AhpError::InvalidParams(e)),
            Ok(None) => {
                return Err(AhpError::UnsupportedProtocolVersion {
                    supported: SUPPORTED_PROTOCOL_VERSIONS
                        .iter()
                        .map(|v| (*v).to_string())
                        .collect(),
                });
            }
            Ok(Some(v)) => v.to_string(),
        };
        let mut st = self.lock();
        let conn = st
            .conns
            .get_mut(&conn_id)
            .ok_or_else(|| AhpError::Internal("connection is gone".into()))?;
        if conn.client_id.is_some() {
            return Err(AhpError::InvalidRequest(
                "connection is already initialized".into(),
            ));
        }
        conn.client_id = Some(p.client_id.clone());
        let mut snapshots = Vec::new();
        for channel in p.initial_subscriptions.unwrap_or_default() {
            if let Ok(s) = st.snapshot(&channel) {
                if let Some(c) = st.conns.get_mut(&conn_id) {
                    c.subs.insert(channel);
                }
                snapshots.push(s);
            }
        }
        let result = InitializeResult {
            protocol_version: version,
            server_seq: i64::try_from(st.seq).unwrap_or(i64::MAX),
            server_info: Some(Implementation {
                name: st.cfg.server_name.clone(),
                version: Some(st.cfg.server_version.clone()),
                title: Some("Ouroboros".into()),
            }),
            meta: None,
            snapshots,
            default_directory: st.cfg.working_directories.first().map(|d| path_to_uri(d)),
            completion_trigger_characters: None,
            terminal_command_prefix: None,
            telemetry: None,
            automations: None,
        };
        Ok(to_json(&result))
    }

    /// Reconnect always answers with fresh snapshots; there is no action replay log.
    fn reconnect(&self, conn_id: u64, params: Value) -> Result<Value, AhpError> {
        let p: ReconnectParams = parse(params)?;
        if p.client_id.trim().is_empty() {
            return Err(AhpError::InvalidParams("clientId must not be empty".into()));
        }
        let mut st = self.lock();
        let conn = st
            .conns
            .get_mut(&conn_id)
            .ok_or_else(|| AhpError::Internal("connection is gone".into()))?;
        if conn.client_id.is_some() {
            return Err(AhpError::InvalidRequest(
                "connection is already initialized".into(),
            ));
        }
        conn.client_id = Some(p.client_id);
        let mut snapshots = Vec::new();
        for channel in p.subscriptions {
            if let Ok(s) = st.snapshot(&channel) {
                if let Some(c) = st.conns.get_mut(&conn_id) {
                    c.subs.insert(channel);
                }
                snapshots.push(s);
            }
        }
        Ok(to_json(&ReconnectResult::Snapshot(
            ReconnectSnapshotResult { snapshots },
        )))
    }

    /// Loads the page of turns older than the cursor into the chat with `chat/turnsLoaded`
    /// before answering, as AHP requires. A cursor for turns already loaded is a no-op.
    fn fetch_turns(&self, params: Value) -> Result<Value, AhpError> {
        let channel = channel_param(&params)?;
        match channel_kind(&channel) {
            ChannelKind::Chat => {}
            ChannelKind::Root => {
                return Err(AhpError::InvalidParams("fetchTurns targets a chat".into()));
            }
            ChannelKind::Session | ChannelKind::Other => return Err(AhpError::NotFound(channel)),
        }
        let mut st = self.lock();
        let chat = st
            .chats
            .get_mut(&channel)
            .ok_or_else(|| AhpError::NotFound(channel.clone()))?;
        let unknown = || AhpError::InvalidParams("cursor is not one this server issued".into());
        let from = match params.get("cursor") {
            None | Some(Value::Null) => chat.loaded_from,
            Some(c) => {
                let id = c
                    .as_str()
                    .and_then(|c| c.strip_prefix("before:"))
                    .ok_or_else(unknown)?;
                chat.turns
                    .iter()
                    .position(|t| t["id"] == id)
                    .filter(|i| *i >= chat.loaded_from)
                    .ok_or_else(unknown)?
            }
        };
        if from > chat.loaded_from || chat.loaded_from == 0 {
            return Ok(json!({}));
        }
        let start = from.saturating_sub(FETCH_PAGE);
        let turns = chat.turns.get(start..from).unwrap_or_default().to_vec();
        chat.loaded_from = start;
        let mut action = json!({"type": "chat/turnsLoaded", "turns": turns});
        if let Some(next) = turns_cursor(chat) {
            merge(&mut action, json!({"turnsNextCursor": next}));
        }
        st.publish(&channel, action, None);
        Ok(json!({}))
    }

    fn list_sessions(&self, params: Value) -> Result<Value, AhpError> {
        let p: ListSessionsParams = parse(params)?;
        if p.channel != ROOT {
            return Err(AhpError::InvalidParams(
                "listSessions targets ahp-root://".into(),
            ));
        }
        let limit = match p.limit {
            None => LIST_LIMIT_DEFAULT,
            Some(n) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
            Some(_) => return Err(AhpError::InvalidParams("limit must be positive".into())),
        };
        let start = match &p.cursor {
            None => 0,
            Some(c) => c.parse::<usize>().map_err(|_| {
                AhpError::InvalidParams("cursor is not one this server issued".into())
            })?,
        };
        let st = self.lock();
        let all: Vec<&Session> = st.sessions.iter().collect();
        let end = start.saturating_add(limit).min(all.len());
        let items = all
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|s| st.summary(s))
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = (end < all.len()).then(|| end.to_string());
        Ok(to_json(&ListSessionsResult { next_cursor, items }))
    }

    fn subscribe(&self, conn_id: u64, params: Value) -> Result<Value, AhpError> {
        let p: SubscribeParams = parse(params)?;
        let mut st = self.lock();
        let snapshot = st.snapshot(&p.channel)?;
        if let Some(c) = st.conns.get_mut(&conn_id) {
            c.subs.insert(p.channel);
        }
        Ok(to_json(&SubscribeResult {
            snapshot: Some(snapshot),
        }))
    }

    fn dispose_session(&self, params: Value) -> Result<Value, AhpError> {
        let channel = channel_param(&params)?;
        let mut st = self.lock();
        let Some(pos) = st.sessions.iter().position(|s| s.uri == channel) else {
            return Err(AhpError::SessionNotFound(channel));
        };
        if st.sessions[pos].primary {
            return Err(AhpError::PermissionDenied(
                "the primary Ouroboros session cannot be disposed".into(),
            ));
        }
        let session = st.sessions.remove(pos);
        st.dirty = true;
        for chat_uri in &session.chats {
            st.stop_turn(
                chat_uri,
                None,
                PeerToolError::SessionNotFound(session.uri.clone()),
            );
            st.chats.remove(chat_uri);
        }
        let params = to_json(&SessionRemovedParams {
            channel: ROOT.into(),
            session: session.uri,
        });
        st.notify_root("root/sessionRemoved", params);
        Ok(json!({}))
    }

    fn dispatch_action(
        &self,
        conn_id: u64,
        params: Value,
        is_request: bool,
    ) -> Result<Value, AhpError> {
        let p: DispatchActionParams = parse(params)?;
        if let StateAction::Unknown(v) = &p.action {
            return match v.get("type").and_then(Value::as_str) {
                None => Err(AhpError::InvalidParams("action has no `type`".into())),
                Some(t) if is_handled_type(t) => {
                    Err(AhpError::InvalidParams(format!("malformed `{t}` action")))
                }
                Some(t) => Err(AhpError::InvalidParams(format!("unsupported action `{t}`"))),
            };
        }
        let mut st = self.lock();
        let (client_id, subscribed) = match st.conns.get(&conn_id) {
            Some(c) => (
                c.client_id.clone().unwrap_or_default(),
                c.subs.contains(&p.channel),
            ),
            None => return Err(AhpError::Internal("connection is gone".into())),
        };
        let origin = ActionOrigin {
            client_id: client_id.clone(),
            client_seq: p.client_seq,
        };
        let outcome = match channel_kind(&p.channel) {
            ChannelKind::Chat if !st.chats.contains_key(&p.channel) => {
                Err(AhpError::NotFound(p.channel.clone()))
            }
            ChannelKind::Session if !st.sessions.iter().any(|s| s.uri == p.channel) => {
                Err(AhpError::SessionNotFound(p.channel.clone()))
            }
            ChannelKind::Chat | ChannelKind::Session if !subscribed => {
                Err(AhpError::PermissionDenied(format!(
                    "subscribe to {} before dispatching actions on it",
                    p.channel
                )))
            }
            ChannelKind::Chat => {
                st.apply_chat_action(&p.channel, &client_id, &origin, p.action.clone())
            }
            ChannelKind::Session => {
                st.apply_session_action(&p.channel, &client_id, &origin, p.action.clone())
            }
            ChannelKind::Root | ChannelKind::Other => Err(AhpError::InvalidParams(
                "clients cannot dispatch actions on this channel".into(),
            )),
        };
        match outcome {
            Ok(()) => Ok(json!({})),
            Err(e) => {
                let unknown_channel =
                    matches!(e, AhpError::NotFound(_) | AhpError::SessionNotFound(_));
                if !is_request && !unknown_channel {
                    st.reject(conn_id, &p.channel, p.action, origin, e.to_string());
                }
                Err(e)
            }
        }
    }

    /// The Sense Protocol host's reply frames, rendered as AHP actions.
    pub fn handle_outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.lock().outbound(params)
    }

    /// A prompt could not reach the host; fail its turn so it never dangles. A `pending`
    /// message is then no longer saved, because the chat says that it failed. One whose turn
    /// the host's own output already ended is told on its own. While the sense stops, nothing
    /// is said and the message stays saved for the next start.
    pub fn delivery_failed(&self, chat: &str, turn_id: &str, pending: Option<&str>, reason: &str) {
        let mut st = self.lock();
        if st.closed {
            return;
        }
        let Some(c) = st.chats.get_mut(chat) else {
            return;
        };
        let item = pending
            .and_then(|id| c.inflight.iter().position(|i| i.id == id))
            .map(|at| c.inflight.remove(at));
        let active = c.active.as_ref().map(|t| t.id.clone());
        st.dirty |= item.is_some();
        match (active, item) {
            (Some(active), _) if active == turn_id => st.end_turn(
                chat,
                End::Error(reason.into()),
                None,
                PeerToolError::ShuttingDown,
            ),
            (Some(active), Some(item)) => {
                let words = excerpt(&clean_prompt(&item.message).text);
                st.push_part(
                    chat,
                    &active,
                    json!({"kind": "systemNotification",
                        "content": format!("Your message \"{words}\" did not reach Ouroboros ({reason}).")}),
                );
            }
            (None, Some(item)) => st.refused_turn(chat, item, reason),
            (_, None) => {}
        }
    }

    /// Whether pending message `id` became a turn and the host has yet to take it.
    pub(crate) fn is_pending_wanted(&self, chat: &str, id: &str) -> bool {
        let st = self.lock();
        !st.closed
            && st
                .chats
                .get(chat)
                .is_some_and(|c| c.inflight.iter().any(|i| i.id == id))
    }

    /// Whether the answer to approval `id` still waits for the host: its turn can be cancelled
    /// first, which takes the answer back.
    pub(crate) fn is_answer_wanted(&self, chat: &str, id: &str) -> bool {
        self.lock().chats.get(chat).is_some_and(|c| {
            c.approvals
                .iter()
                .any(|p| p.request_id == id && p.answer.is_some())
        })
    }

    /// Whether steering message `id` still waits for the host: a client can remove or replace
    /// it before it is sent.
    pub(crate) fn is_steering_pending(&self, chat: &str, id: &str) -> bool {
        self.lock()
            .chats
            .get(chat)
            .and_then(|c| c.steering.as_ref())
            .is_some_and(|s| s.item.id == id)
    }

    /// The host acknowledged steering message `id`. Only now does it leave the chat's pending
    /// state, with `chat/pendingMessageRemoved`.
    pub(crate) fn steering_delivered(&self, chat: &str, id: &str) {
        let mut st = self.lock();
        let taken = st
            .chats
            .get_mut(chat)
            .filter(|c| c.steering.as_ref().is_some_and(|s| s.item.id == id))
            .and_then(|c| c.steering.take())
            .is_some();
        if taken {
            st.dirty = true;
            st.publish(
                chat,
                json!({"type": "chat/pendingMessageRemoved", "kind": "steering", "id": id}),
                None,
            );
        }
    }

    /// Steering message `id` did not reach the host, for `failure`, and never disappears
    /// unseen. One the host may still take (`retry`) stays pending: the running turn says so
    /// and it runs as the next turn when that turn ends, or at once when the turn ended while
    /// it was being sent. One the host refused for good leaves the pending state: the running
    /// turn says why, or, with none running, it shows as a turn of its own that ends with the
    /// reason.
    pub(crate) fn steering_failed(&self, chat: &str, id: &str, failure: &str, retry: bool) {
        let mut st = self.lock();
        if st.closed {
            return;
        }
        let (message, turn) = {
            let Some(c) = st.chats.get_mut(chat) else {
                return;
            };
            let Some(s) = c.steering.as_mut().filter(|s| s.item.id == id) else {
                return;
            };
            if retry {
                s.sending = false;
            }
            let message = s.item.message.clone();
            (message, c.active.as_ref().map(|t| t.id.clone()))
        };
        if retry {
            match turn {
                Some(turn) => st.note_steering(chat, &turn, id, &message, failure),
                None => st.start_next_queued(chat),
            }
            return;
        }
        let Some(item) = st
            .chats
            .get_mut(chat)
            .and_then(|c| c.steering.take())
            .map(|s| s.item)
        else {
            return;
        };
        st.dirty = true;
        st.publish(
            chat,
            json!({"type": "chat/pendingMessageRemoved", "kind": "steering", "id": id}),
            None,
        );
        match turn {
            Some(turn) => st.note_steering(chat, &turn, id, &message, failure),
            None => st.refused_turn(chat, item, failure),
        }
    }

    /// The host accepted a pending message that had already become a turn.
    pub(crate) fn pending_delivered(&self, chat: &str, id: &str) {
        let mut st = self.lock();
        let changed = if let Some(c) = st.chats.get_mut(chat) {
            let before = c.inflight.len();
            c.inflight.retain(|item| item.id != id);
            before != c.inflight.len()
        } else {
            false
        };
        st.dirty |= changed;
    }

    /// Publishes an approval choice only after the host accepts it.
    pub(crate) fn approval_delivered(&self, chat_uri: &str, request_id: &str) {
        let mut st = self.lock();
        let (pending, action, origin) = {
            let Some(chat) = st.chats.get_mut(chat_uri) else {
                return;
            };
            let Some(pos) = chat
                .approvals
                .iter()
                .position(|p| p.request_id == request_id)
            else {
                return;
            };
            let Some((action, origin)) = chat.approvals[pos].answer.take() else {
                return;
            };
            (chat.approvals.remove(pos), action, origin)
        };
        let chosen = action
            .selected_option_id
            .as_deref()
            .and_then(|id| pending.options.iter().find(|o| o.id == id))
            .or_else(|| {
                pending
                    .options
                    .iter()
                    .find(|o| o.approve == action.approved)
            });
        let selected = chosen.map(ApprovalOption::to_json);
        let label = chosen.map(|o| o.label.clone());
        let approved = action.approved;
        let tool_call_id = action.tool_call_id.clone();
        st.publish(
            chat_uri,
            to_json(&StateAction::ChatToolCallConfirmed(action)),
            Some(origin),
        );
        let mut part = st.tool_part(chat_uri, &tool_call_id).unwrap_or_default();
        for key in ["status", "confirmationTitle", "options"] {
            if let Some(o) = part.as_object_mut() {
                o.remove(key);
            }
        }
        if let Some(option) = selected {
            merge(&mut part, json!({"selectedOption": option}));
        }
        if approved {
            let done = match label {
                Some(l) => format!("Approved: {l}"),
                None => "Approved".to_string(),
            };
            st.publish(
                chat_uri,
                json!({"type": "chat/toolCallComplete", "turnId": pending.turn_id,
                    "toolCallId": tool_call_id,
                    "result": {"success": true, "pastTenseMessage": done}}),
                None,
            );
            merge(
                &mut part,
                json!({"status": "completed", "confirmed": "user-action", "success": true,
                    "pastTenseMessage": done}),
            );
        } else {
            merge(
                &mut part,
                json!({"status": "cancelled", "reason": "denied"}),
            );
        }
        st.set_tool_part(chat_uri, &tool_call_id, part);
        let finish = st.chats.get(chat_uri).is_some_and(|c| {
            c.approvals.is_empty() && c.active.as_ref().is_some_and(|t| t.finishing)
        });
        if finish {
            st.end_turn(chat_uri, End::Complete, None, PeerToolError::ShuttingDown);
        }
    }

    /// Says in the running turn that the answer to approval `request_id` still waits.
    pub(crate) fn answer_waits(&self, chat_uri: &str, request_id: &str, reason: &str) {
        self.note_answer(
            chat_uri,
            request_id,
            false,
            &format!(
                "Your answer has not reached Ouroboros yet ({reason}). It is sent as soon as \
                 Ouroboros can take it. Stop this turn to take it back."
            ),
        );
    }

    /// The host refused the answer to approval `request_id`, so a client can answer it again.
    /// The client that gave it has shown it already, and takes it back on this rejection.
    pub(crate) fn answer_refused(&self, chat_uri: &str, request_id: &str, reason: &str) {
        self.note_answer(
            chat_uri,
            request_id,
            true,
            &format!("Ouroboros refused your answer ({reason}). The approval is still pending."),
        );
    }

    fn note_answer(&self, chat_uri: &str, request_id: &str, refused: bool, content: &str) {
        let mut st = self.lock();
        let Some(pending) = st
            .chats
            .get_mut(chat_uri)
            .and_then(|c| c.approvals.iter_mut().find(|p| p.request_id == request_id))
        else {
            return;
        };
        let turn = pending.turn_id.clone();
        if refused && let Some((action, origin)) = pending.answer.take() {
            pending.refused += 1;
            let conns: Vec<u64> = st
                .conns
                .iter()
                .filter(|(_, c)| c.client_id.as_deref() == Some(origin.client_id.as_str()))
                .map(|(id, _)| *id)
                .collect();
            for conn in conns {
                st.reject(
                    conn,
                    chat_uri,
                    StateAction::ChatToolCallConfirmed(action.clone()),
                    origin.clone(),
                    content.into(),
                );
            }
        }
        st.push_part(
            chat_uri,
            &turn,
            json!({"kind": "systemNotification", "content": content}),
        );
    }
}

fn is_handled_type(t: &str) -> bool {
    matches!(
        t,
        "chat/turnStarted"
            | "chat/pendingMessageSet"
            | "chat/pendingMessageRemoved"
            | "chat/turnCancelled"
            | "chat/toolCallComplete"
            | "chat/toolCallConfirmed"
            | "chat/toolCallResultConfirmed"
            | "chat/queuedMessagesReordered"
            | "session/activeClientSet"
            | "session/activeClientRemoved"
    )
}

fn channel_param(params: &Value) -> Result<String, AhpError> {
    params
        .get("channel")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AhpError::InvalidParams("`channel` is required".into()))
}

impl State {
    fn announce_session(&mut self, uri: &str) {
        let Some(summary) = self
            .sessions
            .iter()
            .find(|s| s.uri == uri)
            .map(|s| self.summary(s))
        else {
            return;
        };
        if let Ok(summary) = summary {
            let params = to_json(&SessionAddedParams {
                channel: ROOT.into(),
                summary,
            });
            self.notify_root("root/sessionAdded", params);
        }
        let active =
            i64::try_from(self.chats.values().filter(|c| c.active.is_some()).count()).unwrap_or(0);
        self.publish(
            ROOT,
            json!({"type": "root/activeSessionsChanged", "activeSessions": active}),
            None,
        );
    }

    fn apply_session_action(
        &mut self,
        channel: &str,
        client_id: &str,
        origin: &ActionOrigin,
        action: StateAction,
    ) -> Result<(), AhpError> {
        match &action {
            StateAction::SessionActiveClientSet(a) => {
                if a.active_client.client_id != client_id {
                    return Err(AhpError::PermissionDenied(
                        "a client can only register its own tools".into(),
                    ));
                }
                if let Some(s) = self.sessions.iter_mut().find(|s| s.uri == channel) {
                    s.active_clients.retain(|c| c.client_id != client_id);
                    s.active_clients.push(a.active_client.clone());
                }
            }
            StateAction::SessionActiveClientRemoved(a) => {
                if a.client_id != client_id {
                    return Err(AhpError::PermissionDenied(
                        "a client can only remove its own registration".into(),
                    ));
                }
                if let Some(s) = self.sessions.iter_mut().find(|s| s.uri == channel) {
                    s.active_clients.retain(|c| c.client_id != client_id);
                }
            }
            _ => return Err(AhpError::InvalidParams(action_name(&action))),
        }
        self.publish(channel, to_json(&action), Some(origin.clone()));
        Ok(())
    }

    fn apply_chat_action(
        &mut self,
        chat_uri: &str,
        client_id: &str,
        origin: &ActionOrigin,
        action: StateAction,
    ) -> Result<(), AhpError> {
        match action {
            StateAction::ChatTurnStarted(a) => {
                if self
                    .chats
                    .get(chat_uri)
                    .is_some_and(|c| c.seen.contains(&a.turn_id))
                {
                    return Ok(());
                }
                self.guard_prompt(chat_uri)?;
                if self.chats.get(chat_uri).is_some_and(|c| c.active.is_some()) {
                    return Err(AhpError::TurnInProgress(chat_uri.into()));
                }
                let attachments = self.prepare_prompt(&a.message)?;
                self.begin_turn(
                    chat_uri,
                    &a.turn_id,
                    &a.started_at,
                    to_json(&a.message),
                    Some(origin.clone()),
                    a.queued_message_id.as_deref(),
                    Some(client_id.into()),
                    false,
                );
                let params = inbound_for(
                    &PromptSource {
                        chat: chat_uri,
                        client_id,
                        client_seq: Some(origin.client_seq),
                        item_id: &a.turn_id,
                        pending: false,
                        steer: false,
                        sent_at: now_ms(),
                    },
                    &a.message,
                    &attachments,
                );
                self.deliver(InboundJob {
                    params,
                    chat: chat_uri.into(),
                    turn_id: Some(a.turn_id),
                    steering: None,
                    pending: None,
                    approval: None,
                });
                Ok(())
            }
            StateAction::ChatPendingMessageSet(a) => {
                self.guard_prompt(chat_uri)?;
                let seen = format!("pending:{}", a.id);
                let steering = matches!(a.kind, PendingMessageKind::Steering);
                // Setting again a steering message the host has not taken (a failed delivery
                // left it pending) sends it again; any other repeat is a duplicate.
                let again = steering
                    && self.chats.get(chat_uri).is_some_and(|c| {
                        c.steering
                            .as_ref()
                            .is_some_and(|s| s.item.id == a.id && !s.sending)
                    });
                if !again
                    && self
                        .chats
                        .get(chat_uri)
                        .is_some_and(|c| c.seen.contains(&seen))
                {
                    return Ok(());
                }
                let attachments = self.prepare_prompt(&a.message)?;
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                chat.seen.insert(seen);
                let busy = chat.active.is_some();
                if steering {
                    // AHP keeps one steering message per chat: a new one replaces the last.
                    chat.steering = None;
                }
                let item = QueuedItem {
                    id: a.id.clone(),
                    message: a.message.clone(),
                    client_id: client_id.into(),
                    attachments,
                };
                if steering {
                    chat.steering = Some(PendingSteer {
                        item: item.clone(),
                        sending: false,
                    });
                } else {
                    chat.queued.push_back(item.clone());
                }
                self.dirty = true;
                self.flush();
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatPendingMessageSet(a)),
                    Some(origin.clone()),
                );
                if !busy {
                    self.start_next_queued(chat_uri);
                } else if steering {
                    self.steer(chat_uri, item);
                }
                Ok(())
            }
            StateAction::ChatPendingMessageRemoved(a) => {
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                if chat.steering.as_ref().is_some_and(|s| s.item.id == a.id) {
                    // A steering message the host has not taken yet is not sent again, and
                    // never runs as a turn of its own.
                    chat.steering = None;
                } else {
                    let before = chat.queued.len();
                    chat.queued.retain(|i| i.id != a.id);
                    if chat.queued.len() == before {
                        return Err(AhpError::InvalidParams(format!(
                            "no pending message `{}`",
                            a.id
                        )));
                    }
                }
                self.dirty = true;
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatPendingMessageRemoved(a)),
                    Some(origin.clone()),
                );
                Ok(())
            }
            StateAction::ChatTurnCancelled(a) => {
                let matches = self
                    .chats
                    .get(chat_uri)
                    .and_then(|c| c.active.as_ref())
                    .is_some_and(|t| t.id == a.turn_id);
                if !matches {
                    return Err(AhpError::InvalidParams(
                        "no matching active turn to cancel".into(),
                    ));
                }
                self.stop_turn(
                    chat_uri,
                    Some(origin.clone()),
                    PeerToolError::Invalid("the turn was cancelled".into()),
                );
                Ok(())
            }
            StateAction::ChatToolCallComplete(a) => {
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                let waiter = chat
                    .waiters
                    .get(&a.tool_call_id)
                    .ok_or_else(|| AhpError::InvalidParams("tool call is not running".into()))?;
                if waiter.client_id != client_id || waiter.turn_id != a.turn_id {
                    return Err(AhpError::PermissionDenied(
                        "only the owning client can complete this tool call".into(),
                    ));
                }
                let result = a.result.clone();
                if let Some(w) = chat.waiters.remove(&a.tool_call_id) {
                    let _ = w.tx.send(Ok(result));
                }
                let close_turn =
                    chat.waiters.is_empty() && chat.active.as_ref().is_some_and(|t| t.ephemeral);
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatToolCallComplete(a)),
                    Some(origin.clone()),
                );
                if close_turn {
                    self.end_turn(chat_uri, End::Complete, None, PeerToolError::ShuttingDown);
                }
                Ok(())
            }
            StateAction::ChatToolCallConfirmed(a) => {
                self.confirm_approval(chat_uri, client_id, origin, a)
            }
            StateAction::ChatToolCallResultConfirmed(_) => Err(AhpError::InvalidParams(
                "no tool call is awaiting result confirmation".into(),
            )),
            StateAction::ChatQueuedMessagesReordered(a) => {
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                // AHP: unknown ids are ignored and unlisted messages keep their order at the end.
                let mut rest: Vec<QueuedItem> = chat.queued.drain(..).collect();
                let mut ordered = VecDeque::new();
                for id in &a.order {
                    if let Some(i) = rest.iter().position(|q| &q.id == id) {
                        ordered.push_back(rest.remove(i));
                    }
                }
                ordered.extend(rest);
                chat.queued = ordered;
                self.dirty = true;
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatQueuedMessagesReordered(a)),
                    Some(origin.clone()),
                );
                Ok(())
            }
            other => Err(AhpError::InvalidParams(action_name(&other))),
        }
    }

    /// A client approved or denied an approval card. The choice is checked against the card
    /// (its turn, its options, and that `approved` agrees with the option picked) and the
    /// host gets an `ApprovalAnswer` with the digest it issued for that option.
    fn confirm_approval(
        &mut self,
        chat_uri: &str,
        client_id: &str,
        origin: &ActionOrigin,
        a: ChatToolCallConfirmedAction,
    ) -> Result<(), AhpError> {
        let chat = self
            .chats
            .get_mut(chat_uri)
            .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
        let pos = chat
            .approvals
            .iter()
            .position(|p| p.request_id == a.tool_call_id)
            .ok_or_else(|| {
                AhpError::InvalidParams("no tool call is awaiting confirmation".into())
            })?;
        let pending = &chat.approvals[pos];
        if pending.turn_id != a.turn_id {
            return Err(AhpError::InvalidParams(format!(
                "tool call {} belongs to turn {}",
                a.tool_call_id, pending.turn_id
            )));
        }
        if pending.answer.is_some() {
            return Err(AhpError::InvalidParams(
                "the approval answer is still being delivered".into(),
            ));
        }
        let chosen = match a.selected_option_id.as_deref() {
            Some(id) => Some(pending.options.iter().find(|o| o.id == id).ok_or_else(|| {
                AhpError::InvalidParams(format!("`{id}` is not an option of this approval"))
            })?),
            None => pending.options.iter().find(|o| o.approve == a.approved),
        };
        if chosen.is_some_and(|o| o.approve != a.approved) {
            let verb = if a.approved { "approve" } else { "deny" };
            return Err(AhpError::InvalidParams(format!(
                "the option picked does not {verb} this approval"
            )));
        }
        // Without a deny option, a denial carries the card's digest: the host issues one per
        // approval and checks the decision separately.
        let Some(digest) = chosen
            .or_else(|| pending.options.first())
            .map(|o| o.digest.clone())
        else {
            return Err(AhpError::Internal("approval has no options".into()));
        };
        let approved = a.approved;
        let decision = if approved {
            Decision::Granted
        } else {
            Decision::Denied
        };
        let request_id = pending.request_id.clone();
        let mut idempotency_key = format!("ahp:{chat_uri}:input:{request_id}");
        if pending.refused > 0 {
            idempotency_key.push_str(&format!(":{}", pending.refused));
        }
        let params = InboundParams {
            idempotency_key,
            transport: crate::TRANSPORT.into(),
            conversation_id: chat_uri.into(),
            thread_id: None,
            sender_external_id: client_id.into(),
            sent_at: now_ms(),
            content_blocks: vec![ContentBlock::ApprovalAnswer {
                request_id: request_id.clone(),
                digest,
                decision,
            }],
            attachments: vec![],
            transport_meta: json!({
                "ahp": {"channel": chat_uri, "client_id": client_id},
                "admitted": true,
            }),
        };
        chat.approvals[pos].answer = Some((a, origin.clone()));
        self.deliver(InboundJob {
            params,
            chat: chat_uri.into(),
            turn_id: None,
            steering: None,
            pending: None,
            approval: Some(request_id),
        });
        Ok(())
    }

    fn guard_prompt(&self, chat_uri: &str) -> Result<(), AhpError> {
        if self.paused {
            return Err(AhpError::PermissionDenied("Ouroboros is paused".into()));
        }
        if !self.chats.contains_key(chat_uri) {
            return Err(AhpError::NotFound(chat_uri.into()));
        }
        Ok(())
    }

    /// Stages the prompt's attached files. A prompt needs words or at least one staged file:
    /// one with neither is refused, saying why each attachment could not be used.
    fn prepare_prompt(&self, message: &Message) -> Result<Attachments, AhpError> {
        let attachments = self.stager.stage(message);
        if clean_prompt(message).text.trim().is_empty() && attachments.refs.is_empty() {
            return Err(AhpError::InvalidParams(attachments.refusal()));
        }
        Ok(attachments)
    }

    /// Shows a pending message the host refused, when no turn runs to say so in, as a turn of
    /// its own that ends with the reason (`chat/error`), as a prompt that failed would.
    fn refused_turn(&mut self, chat_uri: &str, item: QueuedItem, failure: &str) {
        let turn_id = self.new_id();
        let started = iso_timestamp(now_ms());
        self.begin_turn(
            chat_uri,
            &turn_id,
            &started,
            to_json(&item.message),
            None,
            Some(&item.id),
            Some(item.client_id),
            false,
        );
        self.end_turn(
            chat_uri,
            End::Error(failure.into()),
            None,
            PeerToolError::ShuttingDown,
        );
    }
}

fn action_name(action: &StateAction) -> String {
    let name = to_json(action)
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    format!("clients may not dispatch `{name}` here")
}
