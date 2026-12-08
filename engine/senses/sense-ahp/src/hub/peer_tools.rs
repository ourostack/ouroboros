//! Outbound calls to tools the connected AHP client advertises in `activeClient.tools`
//! (`send_session_message`, `create_session`, ...): the plugin shows the call as a client-owned
//! tool call in the chat and waits for the client's `chat/toolCallComplete`.

use super::*;
use std::sync::mpsc;
use std::time::Duration;

pub const TOOL_SEND_SESSION_MESSAGE: &str = "send_session_message";
pub const TOOL_CREATE_SESSION: &str = "create_session";
pub const TOOL_GET_SESSIONS_STATUS: &str = "get_sessions_status";
pub const TOOL_LIST_SESSIONS: &str = "list_sessions";

/// One tool an active client has registered on a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisedTool {
    pub client_id: String,
    pub name: String,
    pub title: Option<String>,
}

/// A call to a client tool.
#[derive(Debug, Clone)]
pub struct PeerToolCall {
    /// The session whose active clients are asked; `None` is the primary session.
    pub session: Option<String>,
    pub tool: String,
    pub input: Value,
    pub timeout: Duration,
}

impl PeerToolCall {
    pub fn new(tool: &str, input: Value, timeout: Duration) -> Self {
        Self {
            session: None,
            tool: tool.into(),
            input,
            timeout,
        }
    }
}

type ToolReceiver = mpsc::Receiver<Result<ToolCallResult, PeerToolError>>;

/// Library handle for invoking client tools. Cheap to clone.
#[derive(Clone)]
pub struct PeerTools {
    hub: Arc<Hub>,
}

impl PeerTools {
    pub fn new(hub: Arc<Hub>) -> Self {
        Self { hub }
    }

    /// The tools active clients currently advertise on `session` (primary when `None`).
    pub fn advertised(&self, session: Option<&str>) -> Result<Vec<AdvertisedTool>, PeerToolError> {
        let st = lock(&self.hub.state);
        let s = st.find_session(session)?;
        Ok(s.active_clients
            .iter()
            .flat_map(|c| {
                c.tools.iter().map(|t| AdvertisedTool {
                    client_id: c.client_id.clone(),
                    name: t.name.clone(),
                    title: t.title.clone(),
                })
            })
            .collect())
    }

    /// Invokes a client tool and returns the client's typed result. Fails with
    /// `unsupported_by_peer` when no active client advertises the tool.
    pub fn call(&self, call: PeerToolCall) -> Result<ToolCallResult, PeerToolError> {
        let (chat, call_id, rx) = lock(&self.hub.state).start_tool_call(
            call.session.as_deref(),
            &call.tool,
            &call.input,
        )?;
        match rx.recv_timeout(call.timeout) {
            Ok(result) => result,
            Err(_) => {
                let mut st = lock(&self.hub.state);
                // The result may have landed between the timeout and taking the lock.
                if let Ok(result) = rx.try_recv() {
                    return result;
                }
                st.abandon_tool_call(&chat, &call_id);
                Err(PeerToolError::Timeout { tool: call.tool })
            }
        }
    }

    pub fn send_session_message(
        &self,
        target_session: &str,
        text: &str,
        timeout: Duration,
    ) -> Result<ToolCallResult, PeerToolError> {
        self.call(PeerToolCall::new(
            TOOL_SEND_SESSION_MESSAGE,
            json!({"session": target_session, "message": text}),
            timeout,
        ))
    }

    pub fn get_sessions_status(&self, timeout: Duration) -> Result<ToolCallResult, PeerToolError> {
        self.call(PeerToolCall::new(
            TOOL_GET_SESSIONS_STATUS,
            json!({}),
            timeout,
        ))
    }

    pub fn list_sessions(&self, timeout: Duration) -> Result<ToolCallResult, PeerToolError> {
        self.call(PeerToolCall::new(TOOL_LIST_SESSIONS, json!({}), timeout))
    }

    /// Asks the client to create a task/sub-agent session. On success the session is listed
    /// by `listSessions` from then on; its URI is returned with the tool result.
    pub fn create_session(
        &self,
        title: &str,
        prompt: Option<&str>,
        timeout: Duration,
    ) -> Result<(ToolCallResult, Option<String>), PeerToolError> {
        let mut input = json!({"title": title});
        if let (Some(p), Some(obj)) = (prompt, input.as_object_mut()) {
            obj.insert("prompt".into(), json!(p));
        }
        let result = self.call(PeerToolCall::new(TOOL_CREATE_SESSION, input, timeout))?;
        let spawned = result.success.then(|| {
            let title = result
                .structured_content
                .as_ref()
                .and_then(|c| c.get("title"))
                .and_then(Value::as_str)
                .unwrap_or(title);
            self.hub.register_session(title, &[])
        });
        Ok((result, spawned))
    }
}

impl State {
    fn find_session(&self, uri: Option<&str>) -> Result<&Session, PeerToolError> {
        match uri {
            None => self
                .sessions
                .iter()
                .find(|s| s.primary)
                .ok_or_else(|| PeerToolError::SessionNotFound("primary".into())),
            Some(u) => self
                .sessions
                .iter()
                .find(|s| s.uri == u)
                .ok_or_else(|| PeerToolError::SessionNotFound(u.into())),
        }
    }

    fn start_tool_call(
        &mut self,
        session: Option<&str>,
        tool: &str,
        input: &Value,
    ) -> Result<(String, String, ToolReceiver), PeerToolError> {
        if self.closed {
            return Err(PeerToolError::ShuttingDown);
        }
        let s = self.find_session(session)?;
        let (client_id, display) = s
            .active_clients
            .iter()
            .find_map(|c| {
                c.tools.iter().find(|t| t.name == tool).map(|t| {
                    (
                        c.client_id.clone(),
                        t.title.clone().unwrap_or_else(|| t.name.clone()),
                    )
                })
            })
            .ok_or_else(|| PeerToolError::UnsupportedByPeer {
                session: s.uri.clone(),
                tool: tool.into(),
            })?;
        let chat_uri = s.default_chat.clone();
        let turn_id = match self.chats.get(&chat_uri).and_then(|c| c.active.as_ref()) {
            Some(a) => a.id.clone(),
            None => {
                let id = self.new_id();
                let now = iso_timestamp(now_ms());
                self.begin_turn(
                    &chat_uri,
                    &id,
                    &now,
                    agent_message(""),
                    None,
                    None,
                    None,
                    true,
                );
                id
            }
        };
        let call_id = self.new_id();
        let contributor = json!({"type": "client", "clientId": client_id});
        self.publish(
            &chat_uri,
            json!({
                "type": "chat/toolCallStart",
                "turnId": turn_id,
                "toolCallId": call_id,
                "toolName": tool,
                "displayName": display,
                "contributor": contributor,
            }),
            None,
        );
        self.publish(
            &chat_uri,
            json!({
                "type": "chat/toolCallReady",
                "turnId": turn_id,
                "toolCallId": call_id,
                "invocationMessage": format!("Calling {display}"),
                "toolInput": input.to_string(),
                "contributor": contributor,
                "confirmed": "not-needed",
            }),
            None,
        );
        let (tx, rx) = mpsc::channel();
        if let Some(chat) = self.chats.get_mut(&chat_uri) {
            chat.waiters.insert(
                call_id.clone(),
                Waiter {
                    tx,
                    client_id,
                    turn_id,
                    tool: tool.into(),
                },
            );
        }
        Ok((chat_uri, call_id, rx))
    }

    /// Gives up on a tool call; closes the turn if it existed only for that call.
    fn abandon_tool_call(&mut self, chat_uri: &str, call_id: &str) {
        let close = match self.chats.get_mut(chat_uri) {
            Some(chat) => {
                chat.waiters.remove(call_id);
                chat.waiters.is_empty() && chat.active.as_ref().is_some_and(|a| a.ephemeral)
            }
            None => false,
        };
        if close {
            self.end_turn(chat_uri, End::Cancelled, None, PeerToolError::ShuttingDown);
        }
    }
}
