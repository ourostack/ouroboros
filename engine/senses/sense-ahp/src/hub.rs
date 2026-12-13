//! The AHP server state machine: sessions, chats, subscriptions, turn lifecycle and the bridge
//! to Sense Protocol inbound/outbound. All state lives behind one lock; connection threads
//! only push text frames into per-connection queues, so nothing here blocks on a socket.
//! With a state file configured, every change to sessions, chats or finished turns is saved
//! before the lock is released (see `store`).

use crate::envelope::{PromptSource, inbound_for};
use crate::error::{AhpError, PeerToolError, ServerError, error_response};
use crate::util::{CHAT_PREFIX, ROOT, SESSION_PREFIX, iso_timestamp, lock, path_to_uri};
use ahp_types::actions::{ActionEnvelope, ActionOrigin, StateAction};
use ahp_types::commands::{
    DispatchActionParams, Implementation, InitializeParams, InitializeResult, ListSessionsParams,
    ListSessionsResult, ReconnectParams, ReconnectResult, ReconnectSnapshotResult, SubscribeParams,
    SubscribeResult, UnsubscribeParams,
};
use ahp_types::notifications::{SessionAddedParams, SessionRemovedParams};
use ahp_types::state::{
    ChatInputResponseKind, ChatState, Message, PendingMessageKind, RootState, SessionActiveClient,
    SessionState, SessionSummary, Snapshot, SnapshotState, ToolCallResult,
};
use ahp_types::version::{SUPPORTED_PROTOCOL_VERSIONS, negotiate_protocol_version};
use ouro_sense_sdk::{
    ContentBlock, Decision, DeliveryReceipt, InboundParams, OutboundKind, OutboundParams, RpcError,
    UiAction, UiStyle, code as sense_code, now_ms,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

mod peer_tools;
mod store;
pub use peer_tools::*;

const PRIMARY_SESSION: &str = "ahp-session:/00000000-0000-4000-8000-0000000000a0";
const PRIMARY_CHAT: &str = "ahp-chat:/00000000-0000-4000-8000-0000000000a1";
const LIST_LIMIT_DEFAULT: usize = 100;
const RECEIPT_CAP: usize = 1024;
/// Finished turns a chat keeps (in memory and in the state file); older ones are dropped.
const TURN_HISTORY_CAP: usize = 200;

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
    /// Where sessions, chats and finished turns are saved so a restart keeps them; `None`
    /// keeps them in memory only.
    pub state_file: Option<PathBuf>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            working_directories: Vec::new(),
            provider: "ouroboros".into(),
            server_name: "ouroboros-sense-ahp".into(),
            server_version: env!("CARGO_PKG_VERSION").into(),
            state_file: None,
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

pub(crate) enum Out {
    Text(String),
    Close,
}

struct ConnState {
    tx: Sender<Out>,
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
}

struct PendingInput {
    request_id: String,
    grant_digest: String,
    deny_digest: String,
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

struct QueuedItem {
    id: String,
    message: Message,
    client_id: String,
}

pub(crate) struct Chat {
    uri: String,
    title: String,
    modified_at: String,
    turns: Vec<Value>,
    active: Option<ActiveTurn>,
    queued: VecDeque<QueuedItem>,
    seen: HashSet<String>,
    inputs: Vec<PendingInput>,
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
            seen: HashSet::new(),
            inputs: Vec::new(),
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
}

/// Shared AHP server state. Cheap to clone as `Arc<Hub>`.
pub struct Hub {
    pub(crate) state: Mutex<State>,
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
    json!({"type": "markdown", "id": id, "content": content})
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

    fn send(&mut self, conn_id: u64, line: String) {
        let dead = self
            .conns
            .get(&conn_id)
            .is_some_and(|c| c.tx.send(Out::Text(line)).is_err());
        if dead {
            self.conns.remove(&conn_id);
        }
    }

    fn fanout(&mut self, channel: &str, line: &str) {
        let dead: Vec<u64> = self
            .conns
            .iter()
            .filter(|(_, c)| c.subs.contains(channel))
            .filter(|(_, c)| c.tx.send(Out::Text(line.to_string())).is_err())
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            self.conns.remove(&id);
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
        if matches!(action, StateAction::Unknown(_)) {
            return None;
        }
        self.seq += 1;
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
        match (&chat.active, chat.inputs.is_empty()) {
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
                    obj.insert("turns".into(), Value::Array(c.turns.clone()));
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
        self.end_turn(chat_uri, End::Cancelled, origin, err);
        self.send_to_host(Delivery::Cancel {
            chat: chat_uri.into(),
            turn_id,
            prompt,
        });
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
                parts.push(json!({"type": "error", "error": error}));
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
        chat.modified_at = iso_timestamp(now_ms());
        chat.inputs.clear();
        for (_, w) in chat.waiters.drain() {
            let _ = w.tx.send(Err(waiter_err.clone()));
        }
        self.dirty = true;
        self.publish(chat_uri, action, origin);
        self.start_next_queued(chat_uri);
    }

    fn start_next_queued(&mut self, chat_uri: &str) {
        if self.closed || self.paused {
            return;
        }
        let item = match self.chats.get_mut(chat_uri) {
            Some(c) if c.active.is_none() => c.queued.pop_front(),
            _ => None,
        };
        if let Some(item) = item {
            self.consume_pending(chat_uri, item, PendingMessageKind::Queued);
        }
    }

    fn consume_pending(&mut self, chat_uri: &str, item: QueuedItem, kind: PendingMessageKind) {
        let kind_name = if matches!(kind, PendingMessageKind::Steering) {
            "steering"
        } else {
            "queued"
        };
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
                sent_at: now_ms(),
            },
            &item.message,
        );
        self.deliver(InboundJob {
            params,
            chat: chat_uri.into(),
            turn_id: Some(turn_id),
        });
    }

    fn push_part(&mut self, chat_uri: &str, turn_id: &str, part: Value) {
        if let Some(a) = self.chats.get_mut(chat_uri).and_then(|c| c.active.as_mut()) {
            a.parts.push(part.clone());
        }
        self.publish(
            chat_uri,
            json!({"type": "chat/responsePart", "turnId": turn_id, "part": part}),
            None,
        );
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
    /// replacement part when the text is not an extension.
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
            Some((old_part, _, replaced)) => {
                let replaced = replaced + 1;
                let part_id = format!("{stream_id}-p{replaced}");
                let mut part = markdown_part(&part_id, text);
                if let Some(obj) = part.as_object_mut() {
                    obj.insert("_meta".into(), json!({"ouro.replaces": old_part}));
                }
                self.push_part(chat_uri, &turn_id, part);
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
            .is_some_and(|c| !c.inputs.is_empty());
        if waiting {
            if let Some(a) = self.chats.get_mut(chat_uri).and_then(|c| c.active.as_mut()) {
                a.finishing = true;
            }
        } else {
            self.end_turn(chat_uri, End::Complete, None, PeerToolError::ShuttingDown);
        }
    }

    fn request_approval(&mut self, chat_uri: &str, key: &str, card: &str, actions: &[UiAction]) {
        let Some(grant) = actions
            .iter()
            .find(|a| a.approval_digest.is_some() && a.style != UiStyle::Destructive)
            .or_else(|| actions.iter().find(|a| a.approval_digest.is_some()))
            .and_then(|a| a.approval_digest.clone())
        else {
            return;
        };
        let deny = actions
            .iter()
            .find(|a| a.style == UiStyle::Destructive)
            .and_then(|a| a.approval_digest.clone())
            .unwrap_or_else(|| grant.clone());
        let request_id = format!("approval-{key}");
        if let Some(chat) = self.chats.get_mut(chat_uri) {
            chat.inputs.push(PendingInput {
                request_id: request_id.clone(),
                grant_digest: grant,
                deny_digest: deny,
            });
        }
        self.publish(
            chat_uri,
            json!({"type": "chat/inputRequested", "request": {"id": request_id, "message": card}}),
            None,
        );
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
            });
        }
        let card = p.composed_ui.as_ref().map(|ui| {
            let mut s = format!("**{}**", ui.title);
            if !ui.body.is_empty() {
                s.push_str(&format!("\n\n{}", ui.body));
            }
            for f in &ui.facts {
                s.push_str(&format!("\n- {}: {}", f.label, f.value));
            }
            s
        });
        let approvals = p
            .composed_ui
            .as_ref()
            .map(|ui| ui.actions.clone())
            .unwrap_or_default();
        let has_approval = approvals.iter().any(|a| a.approval_digest.is_some());
        let streamed = !matches!(p.kind, OutboundKind::Message);
        let sid = p
            .stream_id
            .clone()
            .unwrap_or_else(|| p.idempotency_key.clone());
        let dropped = match self.chats.get_mut(&chat_uri) {
            Some(c) if streamed && has_approval => {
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
            });
        }
        let body = if p.text.is_empty() && !has_approval {
            card.clone().unwrap_or_default()
        } else {
            p.text.clone()
        };
        let external = match p.kind {
            OutboundKind::Message => {
                let turn = self.ensure_turn(&chat_uri).ok_or_else(internal_rpc)?;
                let part_id = format!("msg-{}", self.ids + 1);
                self.ids += 1;
                if !body.is_empty() {
                    self.push_part(&chat_uri, &turn, markdown_part(&part_id, &body));
                }
                part_id
            }
            OutboundKind::StreamStart | OutboundKind::StreamUpdate | OutboundKind::StreamFinal => {
                self.stream_text(&chat_uri, &sid, &body)
                    .ok_or_else(internal_rpc)?
            }
        };
        if has_approval {
            let message = card.unwrap_or_default();
            self.request_approval(&chat_uri, &p.idempotency_key, &message, &approvals);
        }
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
        let mut state = State {
            cfg,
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
        Ok(Arc::new(Hub {
            state: Mutex::new(state),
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

    pub(crate) fn register_conn(&self, tx: Sender<Out>) -> u64 {
        let mut st = self.lock();
        let id = st.next_conn;
        st.next_conn += 1;
        if st.closed {
            let _ = tx.send(Out::Close);
        }
        st.conns.insert(
            id,
            ConnState {
                tx,
                client_id: None,
                subs: BTreeSet::new(),
            },
        );
        id
    }

    /// Cleans up after a closed connection: its client tools disappear, tool calls it owned
    /// fail, and turns only it was watching are cancelled so none is left unterminated.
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
                    let orphan_prompt = a.owner.as_deref() == Some(client_id.as_str()) && !watched;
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

    pub fn set_paused(&self, paused: bool) {
        self.lock().paused = paused;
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
            let _ = conn.tx.send(Out::Close);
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
                return;
            }
        };
        let Some(obj) = value.as_object() else {
            let err = AhpError::InvalidRequest("a frame must be a JSON object".into());
            self.reply_raw(conn_id, error_response(&Value::Null, &err));
            return;
        };
        let id = obj.get("id").filter(|v| !v.is_null()).cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if id.is_some() && !obj.contains_key("result") && !obj.contains_key("error") {
                let err = AhpError::InvalidRequest("missing method".into());
                self.reply_raw(conn_id, error_response(&id.unwrap_or(Value::Null), &err));
            }
            return;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let outcome = self.route(conn_id, method, params, id.is_some());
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
            "fetchTurns" => {
                let channel = channel_param(&params)?;
                match channel_kind(&channel) {
                    ChannelKind::Chat if self.lock().chats.contains_key(&channel) => Ok(json!({})),
                    ChannelKind::Chat | ChannelKind::Session | ChannelKind::Other => {
                        Err(AhpError::NotFound(channel))
                    }
                    ChannelKind::Root => {
                        Err(AhpError::InvalidParams("fetchTurns targets a chat".into()))
                    }
                }
            }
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

    /// A prompt could not reach the host; fail its turn so it never dangles.
    pub fn delivery_failed(&self, chat: &str, turn_id: &str, reason: &str) {
        let mut st = self.lock();
        let current = st
            .chats
            .get(chat)
            .and_then(|c| c.active.as_ref())
            .is_some_and(|a| a.id == turn_id);
        if current {
            st.end_turn(
                chat,
                End::Error(reason.into()),
                None,
                PeerToolError::ShuttingDown,
            );
        }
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
            | "chat/inputAnswerChanged"
            | "chat/inputCompleted"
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
                self.guard_prompt(chat_uri, &a.message)?;
                if self.chats.get(chat_uri).is_some_and(|c| c.active.is_some()) {
                    return Err(AhpError::TurnInProgress(chat_uri.into()));
                }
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
                        sent_at: now_ms(),
                    },
                    &a.message,
                );
                self.deliver(InboundJob {
                    params,
                    chat: chat_uri.into(),
                    turn_id: Some(a.turn_id),
                });
                Ok(())
            }
            StateAction::ChatPendingMessageSet(a) => {
                self.guard_prompt(chat_uri, &a.message)?;
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                if chat.seen.contains(&format!("pending:{}", a.id)) {
                    return Ok(());
                }
                chat.seen.insert(format!("pending:{}", a.id));
                let busy = chat.active.is_some();
                let item = QueuedItem {
                    id: a.id.clone(),
                    message: a.message.clone(),
                    client_id: client_id.into(),
                };
                let kind = a.kind;
                self.dirty = true;
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatPendingMessageSet(a)),
                    Some(origin.clone()),
                );
                let steering_now = busy && matches!(kind, PendingMessageKind::Steering);
                if !busy || steering_now {
                    self.consume_pending_into_current(chat_uri, item, kind, busy);
                } else if let Some(c) = self.chats.get_mut(chat_uri) {
                    c.queued.push_back(item);
                }
                Ok(())
            }
            StateAction::ChatPendingMessageRemoved(a) => {
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                let before = chat.queued.len();
                chat.queued.retain(|i| i.id != a.id);
                if chat.queued.len() == before {
                    return Err(AhpError::InvalidParams(format!(
                        "no pending message `{}`",
                        a.id
                    )));
                }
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
            StateAction::ChatToolCallConfirmed(_) | StateAction::ChatToolCallResultConfirmed(_) => {
                Err(AhpError::InvalidParams(
                    "no tool call is awaiting confirmation".into(),
                ))
            }
            StateAction::ChatInputAnswerChanged(a) => {
                let known = self
                    .chats
                    .get(chat_uri)
                    .is_some_and(|c| c.inputs.iter().any(|i| i.request_id == a.request_id));
                if !known {
                    return Err(AhpError::NotFound(format!(
                        "input request {}",
                        a.request_id
                    )));
                }
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatInputAnswerChanged(a)),
                    Some(origin.clone()),
                );
                Ok(())
            }
            StateAction::ChatInputCompleted(a) => {
                let chat = self
                    .chats
                    .get_mut(chat_uri)
                    .ok_or_else(|| AhpError::NotFound(chat_uri.into()))?;
                let pos = chat
                    .inputs
                    .iter()
                    .position(|i| i.request_id == a.request_id)
                    .ok_or_else(|| AhpError::NotFound(format!("input request {}", a.request_id)))?;
                let input = chat.inputs.remove(pos);
                let finish =
                    chat.inputs.is_empty() && chat.active.as_ref().is_some_and(|t| t.finishing);
                let (decision, digest) = match a.response {
                    ChatInputResponseKind::Accept => (Decision::Granted, input.grant_digest),
                    ChatInputResponseKind::Decline | ChatInputResponseKind::Cancel => {
                        (Decision::Denied, input.deny_digest)
                    }
                };
                self.publish(
                    chat_uri,
                    to_json(&StateAction::ChatInputCompleted(a.clone())),
                    Some(origin.clone()),
                );
                self.deliver(InboundJob {
                    params: InboundParams {
                        idempotency_key: format!("ahp:{chat_uri}:input:{}", a.request_id),
                        transport: crate::TRANSPORT.into(),
                        conversation_id: chat_uri.into(),
                        thread_id: None,
                        sender_external_id: client_id.into(),
                        sent_at: now_ms(),
                        content_blocks: vec![ContentBlock::ApprovalAnswer {
                            request_id: input.request_id,
                            digest,
                            decision,
                        }],
                        attachments: vec![],
                        transport_meta: json!({"ahp": {"channel": chat_uri, "client_id": client_id}}),
                    },
                    chat: chat_uri.into(),
                    turn_id: None,
                });
                if finish {
                    self.end_turn(chat_uri, End::Complete, None, PeerToolError::ShuttingDown);
                }
                Ok(())
            }
            other => Err(AhpError::InvalidParams(action_name(&other))),
        }
    }

    fn guard_prompt(&self, chat_uri: &str, message: &Message) -> Result<(), AhpError> {
        if self.paused {
            return Err(AhpError::PermissionDenied("Ouroboros is paused".into()));
        }
        if !self.chats.contains_key(chat_uri) {
            return Err(AhpError::NotFound(chat_uri.into()));
        }
        if crate::envelope::clean_prompt(message)
            .text
            .trim()
            .is_empty()
        {
            return Err(AhpError::InvalidParams("the prompt is empty".into()));
        }
        Ok(())
    }

    /// Starts a turn for an idle chat's pending message, or injects a steering message into
    /// the active turn.
    fn consume_pending_into_current(
        &mut self,
        chat_uri: &str,
        item: QueuedItem,
        kind: PendingMessageKind,
        busy: bool,
    ) {
        if !busy {
            self.consume_pending(chat_uri, item, kind);
            return;
        }
        self.publish(
            chat_uri,
            json!({"type": "chat/pendingMessageRemoved", "kind": "steering", "id": item.id}),
            None,
        );
        let params = inbound_for(
            &PromptSource {
                chat: chat_uri,
                client_id: &item.client_id,
                client_seq: None,
                item_id: &item.id,
                pending: true,
                sent_at: now_ms(),
            },
            &item.message,
        );
        self.deliver(InboundJob {
            params,
            chat: chat_uri.into(),
            turn_id: None,
        });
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
