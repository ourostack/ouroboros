//! BlueBubbles REST client: sends text, replies, edits, tapbacks, typing state, and downloads
//! attachments. Never leaks the server password in error strings.

use crate::delivery::hash;
use crate::event::{is_address, normalize_handle};
use crate::format::{Bubble, StyleRange};
use crate::health::{SendHealth, Unanswered, Verdict, sanitize_error_message};
use crate::names::{Names, names};
use crate::outbound::lock;
use crate::sent_row::Content;
use ouro_sense_sdk::{RpcError, code, now_ms};
use serde_json::{Value, json};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const MAX_ERROR_BODY_BYTES: u64 = 4_096;
/// Keeps one catch-up answer small, whatever piled up; the next pass reads on.
pub(crate) const ROWS_PER_READ: usize = 200;
// 2^53 - 1: Ouroboros 2026-12-25, BlueBubbles sends ROWIDs as JavaScript numbers;
// derived from Number.MAX_SAFE_INTEGER, beyond which distinct rows can round to the same value.
const MAX_EXACT_ROW: u64 = 9_007_199_254_740_991;

/// Returns true when `raw` explicitly uses plain `http://` targeting a loopback host
/// (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(u) = Url::parse(raw.trim()) else {
        return false;
    };
    u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

#[derive(Debug, Clone)]
pub struct BlueBubblesConfig {
    pub base_url: String,
    pub password: String,
    pub allow_loopback_http: bool,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatInfo {
    pub participants: Vec<String>,
    /// BlueBubbles listed somebody, and `participants` names every one it listed.
    pub names_everyone: bool,
    /// Everyone in it is reached over iMessage (a blue-bubble chat), not SMS or RCS.
    pub all_imessage: bool,
    pub name: Option<String>,
}

/// 2 s: Claude 12-24, other messages wait while BlueBubbles names the account; guess, not measured.
const OWN_HANDLES_LIMIT: Duration = Duration::from_secs(2);
/// 5 s: Ouroboros 2026-12-31, #3899, as long as a turn waits to hear what the chat shows, since the
/// answer waits behind this read; guess, not measured.
const SENT_AFTER_LIMIT: Duration = Duration::from_secs(5);
// 5: agent 2027-01-02, #6455, a thousand rows since one message; guess, not measured.
const SENT_AFTER_PAGES: usize = 5;
/// 15 s: Claude 12-24, so a BlueBubbles still starting is soon asked again; guess, not measured.
const OWN_HANDLES_RETRY_MS: u64 = 15 * 1000;
/// 5 min: Claude 12-24, as long as a chat's members are kept; guess, not measured.
const OWN_HANDLES_TTL_MS: u64 = 5 * 60 * 1000;

/// The account's own addresses, and when to ask for them again.
#[derive(Default)]
struct OwnHandles {
    ask_at: u64,
    handles: Vec<String>,
}

impl OwnHandles {
    /// Asks when it is time. No answer, or one that names nobody, leaves the last ones in place.
    fn refresh(&mut self, now: u64, ask: impl FnOnce() -> Option<Vec<String>>) {
        if now < self.ask_at {
            return;
        }
        self.ask_at = now + OWN_HANDLES_RETRY_MS;
        if let Some(handles) = ask().filter(|handles| !handles.is_empty()) {
            self.ask_at = now + OWN_HANDLES_TTL_MS;
            self.handles = handles;
        }
    }
}

pub struct BlueBubblesApi {
    base: Url,
    timeout: Duration,
    password: String,
    agent: ureq::Agent,
    send_health: Arc<SendHealth>,
    own: Mutex<OwnHandles>,
    /// What to call each chat here; everything above this API uses the host's name for it.
    pub(crate) names: Names,
}

/// Only a message found in the destination chat can reach `selectedMessageGuid`.
#[derive(Clone)]
pub(crate) struct ReplyTarget(String);

impl ReplyTarget {
    pub(crate) fn guid(&self) -> &str {
        &self.0
    }
}

/// Copilot, 2026-12-30: an estimate, so that an error BlueBubbles gives at once isn't asked again
/// in the same instant. With both lookups (2 s and 4 s) it leaves 3.75 s of a send's 10 s to post.
const LOOKUP_PAUSE: Duration = Duration::from_millis(250);

/// Every post in a reply, including a formatting fallback, shares one deadline.
#[derive(Clone, Copy)]
pub(crate) struct SendTo<'a> {
    chat: &'a str,
    reply: Option<&'a ReplyTarget>,
    post_by: Instant,
}

/// A post that gave no message. One that only ran out of time may still have sent it.
struct Unsent {
    error: RpcError,
    unanswered: bool,
    /// Whether BlueBubbles got it, so the chat may hold a message of it.
    reached: bool,
}

impl From<RpcError> for Unsent {
    fn from(error: RpcError) -> Self {
        Self {
            error,
            unanswered: false,
            reached: false,
        }
    }
}

impl From<Unsent> for RpcError {
    fn from(unsent: Unsent) -> Self {
        unsent.error
    }
}

impl<'a> SendTo<'a> {
    pub(crate) fn new(
        chat: &'a str,
        reply: Option<&'a ReplyTarget>,
        started: Instant,
        files: usize,
    ) -> Self {
        Self {
            chat,
            reply,
            post_by: started + post_budget(files),
        }
    }

    fn remaining(self, timeout: Duration) -> Result<Duration, RpcError> {
        self.post_by
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .map(|left| left.min(timeout))
            .ok_or_else(|| RpcError {
                code: code::TERMINAL,
                message: "The send deadline passed before this part could be posted.".into(),
                data: Some(json!({"not_sent":true})),
            })
    }
}

/// How long all the posts of a send with this many files may take.
pub(crate) fn post_budget(files: usize) -> Duration {
    // Copilot 2026-12-27: the host waits 15 s per file (at least one).
    // Use the existing 10 s verdict budget per file for posts, leaving
    // time for status, typing cleanup and returning the answer.
    crate::outbound::VERDICT_BY * u32::try_from(files.max(1)).unwrap_or(u32::MAX)
}

const SEND_TOGETHER: &str = "api/v1/message/multipart";

/// Marks a failure to send files and text as one message, before any of it went out.
fn send_separately(mut error: RpcError) -> RpcError {
    error.data = Some(json!({"not_sent": true, "send_separately": true}));
    error
}

/// Whether files and text that couldn't go out as one message can safely go out apart.
pub(crate) fn goes_separately(error: &RpcError) -> bool {
    error
        .data
        .as_ref()
        .is_some_and(|d| d["send_separately"] == true)
}

pub(crate) fn safe_name(filename: &str) -> String {
    let name: String = filename
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\'))
        .collect();
    if name.trim().is_empty() {
        "attachment.bin".into()
    } else {
        name
    }
}

fn target_refusal(why: &str) -> RpcError {
    RpcError {
        code: code::TERMINAL,
        message: format!("Nothing was sent. {why}"),
        data: Some(json!({"not_sent": true, "nothing_sent": true})),
    }
}

/// Nothing was posted, and the ID may be fine: BlueBubbles couldn't be asked about it. Without
/// `not_sent`, which a host reads as an older sense speaking for the first part alone.
pub(crate) fn target_not_looked_up(why: &str) -> RpcError {
    RpcError {
        code: code::RETRYABLE,
        message: format!(
            "Nothing was sent. BlueBubbles could not look up the message this is for: {why}. The message ID may be right; try again in a moment."
        ),
        data: Some(json!({"nothing_sent": true, "target_not_looked_up": true})),
    }
}

impl BlueBubblesApi {
    pub fn new(cfg: BlueBubblesConfig) -> Result<Self, String> {
        Self::with_send_health(cfg, Arc::new(SendHealth::new()))
    }

    /// Remembers in `path` what Messages calls its chats.
    pub fn with_chat_names(mut self, path: std::path::PathBuf) -> Self {
        self.names = Names::kept_in(path);
        self
    }

    pub fn with_send_health(
        cfg: BlueBubblesConfig,
        send_health: Arc<SendHealth>,
    ) -> Result<Self, String> {
        let mut base =
            Url::parse(cfg.base_url.trim()).map_err(|e| format!("bad server url: {e}"))?;
        if cfg.password.trim().is_empty() {
            return Err("BlueBubbles password must not be empty".into());
        }
        match base.scheme() {
            "https" => {}
            "http" if cfg.allow_loopback_http => {
                let host = base.host_str().unwrap_or("");
                if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
                    return Err("plain http is allowed only on loopback".into());
                }
            }
            other => return Err(format!("unsupported scheme `{other}`")),
        }
        if !base.path().ends_with('/') {
            let p = format!("{}/", base.path());
            base.set_path(&p);
        }
        send_health.register_secret(&cfg.password);
        Ok(Self {
            base,
            timeout: cfg.timeout,
            password: cfg.password,
            agent: Self::http_agent(cfg.timeout),
            send_health,
            own: Mutex::default(),
            names: Names::default(),
        })
    }

    fn http_agent(timeout: Duration) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .timeout(timeout)
            .redirects(0)
            // One connection per request. BlueBubbles closes idle keep-alive sockets on its own
            // clock, and ureq never resends a POST with a body, so a reused socket the server
            // closed mid-request failed sends (most often a large attachment) as an I/O error.
            .max_idle_connections(0)
            .build()
    }

    // In ureq 2, Request::timeout cannot shorten the agent's connect timeout.
    fn agent_for(&self, limit: Option<Duration>) -> ureq::Agent {
        match limit {
            Some(left) => Self::http_agent(left.min(self.timeout)),
            None => self.agent.clone(),
        }
    }

    pub fn send_health(&self) -> Arc<SendHealth> {
        Arc::clone(&self.send_health)
    }

    pub(crate) fn server(&self) -> &str {
        self.base.as_str()
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    fn endpoint(&self, path: &str) -> Result<String, RpcError> {
        let mut u = self
            .base
            .join(path.trim_start_matches('/'))
            .map_err(|e| RpcError::new(code::TERMINAL, format!("invalid endpoint: {e}")))?;
        u.query_pairs_mut().append_pair("password", &self.password);
        Ok(u.to_string())
    }

    fn post_json(&self, path: &str, body: &Value, to: Option<SendTo<'_>>) -> Result<Value, Unsent> {
        let url = self.endpoint(path)?;
        let payload = body.to_string();
        let limit = match to {
            Some(to) => Some(to.remaining(self.timeout)?),
            None => None,
        };
        let resp = self
            .agent_for(limit)
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&payload);
        match to {
            Some(to) => self.message_response(path, resp, to, body["tempGuid"].as_str()),
            None => Ok(handle_json_response(path, resp, &self.password)?),
        }
    }

    /// Asks for the messages a send could be for. BlueBubbles can stall for seconds on a busy
    /// Mac (#5363), so a lookup that gets no answer is asked once more, with twice the time.
    fn query_target(&self, ask: &Value) -> Result<Value, RpcError> {
        let path = "api/v1/message/query";
        let url = self.endpoint(path)?;
        let look = |limit| {
            let resp = self
                .agent_for(Some(limit))
                .post(&url)
                .set("Content-Type", "application/json")
                .send_string(&ask.to_string());
            handle_json_response(path, resp, &self.password)
        };
        look(self.lookup_budget()).or_else(|error| {
            if error.code != code::RETRYABLE {
                return Err(error);
            }
            std::thread::sleep(LOOKUP_PAUSE);
            look(self.lookup_budget() * 2)
        })
    }

    // Copilot, 2026-12-27: two seconds is an estimate for local lookups and
    // typing cleanup. Scale it down for clients with a shorter request timeout.
    pub(crate) fn lookup_budget(&self) -> Duration {
        Duration::from_secs(2).min(self.timeout / 6)
    }

    fn message_response(
        &self,
        path: &str,
        resp: Result<ureq::Response, ureq::Error>,
        to: SendTo<'_>,
        temp: Option<&str>,
    ) -> Result<Value, Unsent> {
        message_response(path, resp, &self.password, to, temp, || {
            self.read("api/v1/server/info", Some(self.lookup_budget()))
        })
    }

    pub(crate) fn reply_target(
        &self,
        chat: &str,
        id: Option<&str>,
    ) -> Result<Option<ReplyTarget>, RpcError> {
        id.map(|id| self.resolve_target(chat, id)).transpose()
    }

    /// Query by prefix, not by recency: an older match also makes a short ID ambiguous.
    fn resolve_target(&self, chat: &str, id: &str) -> Result<ReplyTarget, RpcError> {
        let id = id.trim();
        let unverified = || {
            target_refusal(
                "Could not verify the message ID. Check the current conversation_id and that BlueBubbles can read this chat. Use the full message ID.",
            )
        };
        if chat.trim().is_empty()
            || id.is_empty()
            || id.contains(['%', '_'])
            || id.contains(char::is_control)
        {
            return Err(target_refusal(
                "Use the full message ID from the destination chat, without wildcards.",
            ));
        }
        let ask = json!({
            "chatGuid": self.names.of(chat), "with": ["chat"], "limit": ROWS_PER_READ,
            "where": [{
                "statement": "message.guid LIKE :prefix",
                "args": {"prefix": format!("{id}%")},
            }],
        });
        let page = self.query_target(&ask).map_err(|e| {
            if e.code == code::RETRYABLE {
                target_not_looked_up(&e.message)
            } else {
                unverified()
            }
        })?;
        let rows = Self::message_rows(page, &ask, true).map_err(|_| unverified())?;
        let mut matches = Vec::new();
        for (_, row) in &rows {
            let chats = row["chats"]
                .as_array()
                .filter(|c| !c.is_empty())
                .ok_or_else(unverified)?;
            if chats
                .iter()
                .any(|c| c["guid"].as_str().is_none_or(str::is_empty))
            {
                return Err(unverified());
            }
            let linked = &chats[0]["guid"];
            if chats.iter().any(|c| c["guid"] != *linked)
                || (!row["chatGuid"].is_null() && row["chatGuid"] != *linked)
            {
                return Err(unverified());
            }
            if !names(linked, chat) {
                continue;
            }
            let guid = row["guid"]
                .as_str()
                .filter(|s| {
                    !s.is_empty()
                        && !s.starts_with("ouro:")
                        && !s.contains(char::is_whitespace)
                        && !s.contains(char::is_control)
                })
                .ok_or_else(unverified)?;
            if guid
                .get(..id.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(id))
            {
                matches.push(guid);
            }
        }
        matches.sort_unstable();
        matches.dedup();
        if matches.contains(&id) {
            return Ok(ReplyTarget(id.into()));
        }
        match matches.as_slice() {
            [] => Err(target_refusal(
                "No message in this chat matches that ID. Check the latest conversation_id and use the full message_id from that chat's turn context or message heading.",
            )),
            [guid] => Ok(ReplyTarget((*guid).into())),
            _ => {
                // Copilot, 2026-12-27: three examples keep a broad prefix readable; a UX
                // estimate, not a limit on which rows count toward ambiguity.
                let examples = matches[..matches.len().min(3)].join(", ");
                Err(target_refusal(&format!(
                    "That ID matches several messages in this chat. Check the message heading and use its full ID. Matches include: {examples}."
                )))
            }
        }
    }

    /// Sends a text message (optionally replying to a message guid) and returns the server guid.
    pub fn send_text(
        &self,
        chat_guid: &str,
        bubble: &Bubble,
        reply_to_guid: Option<&str>,
        temp_guid: &str,
    ) -> Result<String, RpcError> {
        let started = Instant::now();
        let reply = self.reply_target(chat_guid, reply_to_guid)?;
        self.send_resolved_text(
            SendTo::new(chat_guid, reply.as_ref(), started, 0),
            bubble,
            temp_guid,
        )
    }

    /// Formatting goes along where the chat can show it. A server that refuses the formatted
    /// message (BlueBubbles does below macOS 15) sent nothing, so it goes out again plain.
    pub(crate) fn send_resolved_text(
        &self,
        to: SendTo<'_>,
        bubble: &Bubble,
        temp_guid: &str,
    ) -> Result<String, RpcError> {
        let began = now_ms();
        let send =
            |formatting: &[StyleRange]| self.post_text(to, &bubble.text, formatting, temp_guid);
        let outcome = if bubble.formatting.is_empty()
            || !self.is_imessage(to.chat, Some(to.remaining(self.lookup_budget())?))
        {
            send(&[])
        } else {
            send(&bubble.formatting).or_else(|refused| {
                if refused.error.code == code::TERMINAL
                    && refused
                        .error
                        .data
                        .as_ref()
                        .is_some_and(|meta| meta["not_sent"] == true)
                {
                    send(&[])
                } else {
                    Err(refused)
                }
            })
        };
        self.note_outcome(outcome, to, temp_guid, began, || {
            Content::text(&bubble.text)
        })
    }

    /// Keeps what a post came to in the send health.
    fn note_outcome(
        &self,
        outcome: Result<String, Unsent>,
        to: SendTo<'_>,
        temp_guid: &str,
        began: u64,
        content: impl FnOnce() -> Content,
    ) -> Result<String, RpcError> {
        let now = now_ms();
        let reply = to.reply.map(ReplyTarget::guid);
        let content = (outcome.is_err() || self.send_health.has_unanswered()).then(content);
        let reached = outcome.as_ref().err().is_none_or(|unsent| unsent.reached);
        if let Some(content) = content.as_ref().filter(|_| reached) {
            self.send_health.sent_again(to.chat, reply, content, began);
        }
        match outcome {
            Ok(guid) => {
                self.send_health.record_accepted(now, &guid);
                Ok(guid)
            }
            Err(Unsent {
                error,
                unanswered: false,
                ..
            }) => {
                self.send_health.record_failure(now, &error.message);
                Err(error)
            }
            Err(Unsent { error, .. }) => {
                if let Some(content) = content {
                    self.send_health.record_unanswered(Unanswered::new(
                        to.chat,
                        reply,
                        content,
                        temp_guid,
                        began..=now,
                    ));
                }
                Err(error)
            }
        }
    }

    /// Looks in Messages for what became of a send that got no answer.
    pub(crate) fn look_for_unanswered(&self, send: &Unanswered) {
        let Ok(row) = send.sought().find(self, Instant::now() + self.timeout) else {
            return;
        };
        if let Some(guid) = row["guid"].as_str()
            && let Some(verdict) = delivery_verdict(&row)
        {
            self.send_health.record_found(send, guid, Some(&verdict));
        }
    }

    /// Whether a chat is iMessage, which shows rich text and gives receipts. Since macOS 26 a chat's guid says
    /// `any` instead of its service, so its people's service answers. A lookup that fails
    /// answers no, since plain text reads right everywhere.
    pub(crate) fn is_imessage(&self, chat_guid: &str, limit: Option<Duration>) -> bool {
        self.known_imessage(chat_guid, limit) == Some(true)
    }

    /// As [`Self::is_imessage`], with `None` when BlueBubbles couldn't say, or there was no time
    /// to ask it.
    pub(crate) fn known_imessage(&self, chat_guid: &str, limit: Option<Duration>) -> Option<bool> {
        match self.names.of(chat_guid).split(';').next() {
            Some("iMessage") => Some(true),
            Some("any") if limit.is_some_and(|limit| limit.is_zero()) => None,
            Some("any") => (self.chat_info(chat_guid, limit).ok()).map(|chat| chat.all_imessage),
            _ => Some(false),
        }
    }

    /// Whether this BlueBubbles can send files and text as one message. Before 1.9.8 it takes
    /// the request and fails on the text, without saying that nothing went out.
    pub(crate) fn sends_together(&self, limit: Option<Duration>) -> bool {
        self.read("api/v1/server/info", limit).is_ok_and(|info| {
            let version = info["data"]["server_version"].as_str().unwrap_or_default();
            let numbers: Vec<u64> = version.split('.').map_while(|n| n.parse().ok()).collect();
            numbers >= vec![1, 9, 8]
        })
    }

    fn post_text(
        &self,
        to: SendTo<'_>,
        text: &str,
        formatting: &[StyleRange],
        temp_guid: &str,
    ) -> Result<String, Unsent> {
        let mut payload = json!({
            "chatGuid": self.names.of(to.chat),
            "tempGuid": temp_guid,
            "message": text,
            "method": "private-api",
        });
        if let (Some(reply), Some(obj)) = (to.reply, payload.as_object_mut()) {
            obj.insert("selectedMessageGuid".into(), json!(reply.guid()));
        }
        if let (false, Some(obj)) = (formatting.is_empty(), payload.as_object_mut()) {
            obj.insert("textFormatting".into(), json!(formatting));
        }
        let body = self.post_json("api/v1/message/text", &payload, Some(to))?;
        Ok(extract_guid(&body).unwrap_or_else(|| temp_guid.to_string()))
    }

    /// Sends a local file (optionally replying to a message guid) via BlueBubbles' multipart
    /// attachment endpoint.
    pub fn send_attachment(
        &self,
        chat_guid: &str,
        file_path: &std::path::Path,
        filename: &str,
        mime: &str,
        reply_to_guid: Option<&str>,
        temp_guid: &str,
    ) -> Result<String, RpcError> {
        let started = Instant::now();
        let reply = self.reply_target(chat_guid, reply_to_guid)?;
        let bytes = std::fs::read(file_path).map_err(|e| {
            RpcError::new(
                code::TERMINAL,
                format!("cannot read attachment file: {}", e.kind()),
            )
        })?;
        self.upload(
            SendTo::new(chat_guid, reply.as_ref(), started, 1),
            &bytes,
            filename,
            mime,
            temp_guid,
        )
    }

    pub(crate) fn upload(
        &self,
        to: SendTo<'_>,
        bytes: &[u8],
        filename: &str,
        mime: &str,
        temp_guid: &str,
    ) -> Result<String, RpcError> {
        let path = "api/v1/message/attachment";
        let safe_name = safe_name(filename);
        let chat = self.names.of(to.chat);
        let fields: Vec<_> = [
            ("chatGuid", chat.as_str()),
            ("tempGuid", temp_guid),
            ("name", safe_name.as_str()),
            ("method", "private-api"),
        ]
        .into_iter()
        .chain(to.reply.map(|reply| ("selectedMessageGuid", reply.guid())))
        .collect();
        let began = now_ms();
        let resp = self.post_file(path, to, &fields, bytes, &safe_name, mime)?;
        let outcome = self
            .message_response(path, resp, to, Some(temp_guid))
            .map(|parsed| extract_guid(&parsed).unwrap_or_else(|| temp_guid.to_string()));
        self.note_outcome(outcome, to, temp_guid, began, || Content::File {
            name: safe_name.clone(),
            bytes: bytes.len() as u64,
            digest: hash(bytes),
        })
    }

    /// Gives BlueBubbles a file to send later, and returns what it calls the file. Nothing
    /// reaches the chat, so any failure leaves the file free to go out by itself.
    pub(crate) fn stage(
        &self,
        to: SendTo<'_>,
        bytes: &[u8],
        filename: &str,
        mime: &str,
    ) -> Result<String, RpcError> {
        let path = "api/v1/attachment/upload";
        self.post_file(path, to, &[], bytes, &safe_name(filename), mime)
            .and_then(|resp| handle_json_response(path, resp, &self.password))
            .and_then(|body| {
                body["data"]["path"]
                    .as_str()
                    .filter(|p| !p.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        RpcError::new(code::RETRYABLE, "BlueBubbles did not keep the file")
                    })
            })
            .map_err(send_separately)
    }

    /// Sends staged files, each with its name, and the text under them as one iMessage.
    /// `content` is the same files and text, to find the message by if no answer comes.
    pub(crate) fn send_together(
        &self,
        to: SendTo<'_>,
        staged: &[(String, &str)],
        text: &str,
        temp_guid: &str,
        content: impl FnOnce() -> Content,
    ) -> Result<String, RpcError> {
        let mut parts: Vec<Value> = staged
            .iter()
            .enumerate()
            .map(|(i, (path, name))| {
                json!({"partIndex": i, "attachment": path, "name": safe_name(name)})
            })
            .collect();
        parts.push(json!({"partIndex": parts.len(), "text": text}));
        let mut payload =
            json!({"chatGuid": self.names.of(to.chat), "tempGuid": temp_guid, "parts": parts});
        if let Some(reply) = to.reply {
            payload["selectedMessageGuid"] = json!(reply.guid());
        }
        let began = now_ms();
        let outcome = self
            .post_json(SEND_TOGETHER, &payload, Some(to))
            .map(|body| extract_guid(&body).unwrap_or_else(|| temp_guid.to_string()));
        match outcome {
            Err(unsent) if goes_separately(&unsent.error) => Err(unsent.error),
            outcome => self.note_outcome(outcome, to, temp_guid, began, content),
        }
    }

    fn post_file(
        &self,
        path: &str,
        to: SendTo<'_>,
        fields: &[(&str, &str)],
        bytes: &[u8],
        safe_name: &str,
        mime: &str,
    ) -> Result<Result<ureq::Response, ureq::Error>, RpcError> {
        let url = self.endpoint(path)?;
        let boundary = format!("ouro-bb-boundary-{}", now_ms());
        let safe_mime = if mime.trim().is_empty() || mime.contains(['\r', '\n']) {
            "application/octet-stream"
        } else {
            mime.trim()
        };
        let mut body = Vec::with_capacity(bytes.len() + 512);
        for (field, val) in fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{val}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"{safe_name}\"\r\nContent-Type: {safe_mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        Ok(self
            .agent_for(Some(to.remaining(self.timeout)?))
            .post(&url)
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body))
    }

    /// Edits an already-sent message via the BlueBubbles private API. Counts toward send
    /// health like [`Self::send_text`]: an edit that keeps failing is broken delivery too.
    pub fn edit_message(&self, message_guid: &str, edited_text: &str) -> Result<(), RpcError> {
        let path = format!("api/v1/message/{}/edit", encode_segment(message_guid));
        let payload = json!({
            "editedMessage": edited_text,
            "backwardsCompatibilityMessage": format!("Edited to: {edited_text}"),
            "partIndex": 0,
        });
        let outcome = self.post_json(&path, &payload, None);
        let now = now_ms();
        match outcome {
            Ok(_) => {
                self.send_health.record_ok(now);
                Ok(())
            }
            Err(Unsent { error, .. }) => {
                self.send_health.record_failure(now, &error.message);
                Err(error)
            }
        }
    }

    /// Sends an iMessage tapback (`love`, `like`, `dislike`, `laugh`, `emphasize`, `question`).
    pub fn react(
        &self,
        chat_guid: &str,
        target_message_guid: &str,
        tapback: &str,
    ) -> Result<String, RpcError> {
        let started = Instant::now();
        let target = self.resolve_target(chat_guid, target_message_guid)?;
        let target_message_guid = target.guid();
        let payload = json!({
            "chatGuid": self.names.of(chat_guid),
            "selectedMessageGuid": target_message_guid,
            "reaction": tapback,
            "partIndex": 0,
        });
        let to = SendTo::new(chat_guid, Some(&target), started, 0);
        let body = self.post_json("api/v1/message/react", &payload, Some(to))?;
        Ok(extract_guid(&body).unwrap_or_else(|| format!("react:{target_message_guid}:{tapback}")))
    }

    pub fn set_typing(&self, chat_guid: &str, typing: bool) -> Result<(), RpcError> {
        let path = format!(
            "api/v1/chat/{}/typing",
            encode_segment(&self.names.of(chat_guid))
        );
        let url = self.endpoint(&path)?;
        let resp = if typing {
            self.agent.post(&url).call()
        } else {
            self.agent_for(Some(self.lookup_budget()))
                .delete(&url)
                .call()
        };
        let _ = handle_json_response(&path, resp, &self.password)?;
        Ok(())
    }

    pub fn download_attachment(&self, guid: &str, max_bytes: u64) -> Result<Vec<u8>, RpcError> {
        self.download(guid, max_bytes, None)
    }

    pub(crate) fn download(
        &self,
        guid: &str,
        max_bytes: u64,
        limit: Option<Duration>,
    ) -> Result<Vec<u8>, RpcError> {
        let path = format!("api/v1/attachment/{}/download", encode_segment(guid));
        let url = self.endpoint(&path)?;
        let resp = match self.agent_for(limit).get(&url).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(s, r)) => {
                let detail =
                    error_body(r).and_then(|body| extract_json_error_detail(&body, &self.password));
                let mut refused = classify_status(&path, s, detail.as_deref());
                refused.data = Some(json!({"http_status": s}));
                return Err(refused);
            }
            Err(ureq::Error::Transport(t)) => return Err(classify_transport(&path, &t)),
        };
        if let Some(len) = resp
            .header("content-length")
            .and_then(|s| s.parse::<u64>().ok())
            && len > max_bytes
        {
            return Err(RpcError::new(
                code::TERMINAL,
                format!("attachment exceeds {max_bytes} bytes"),
            ));
        }
        let mut out = Vec::new();
        resp.into_reader()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|_| RpcError::new(code::RETRYABLE, "attachment read failed"))?;
        if (out.len() as u64) > max_bytes {
            return Err(RpcError::new(
                code::TERMINAL,
                format!("attachment exceeds {max_bytes} bytes"),
            ));
        }
        Ok(out)
    }

    /// A chat's member handles and display name (`GET api/v1/chat/<guid>?with=participants`):
    /// new-message webhooks leave `chats[0].participants` empty, even in groups.
    pub fn fetch_chat_info(&self, chat_guid: &str) -> Result<ChatInfo, RpcError> {
        self.chat_info(chat_guid, None)
    }

    /// A GET that gives up after `limit` when that is given, else after the usual timeout.
    fn get_json(&self, path: &str, url: &str, limit: Option<Duration>) -> Result<Value, RpcError> {
        handle_json_response(path, self.agent_for(limit).get(url).call(), &self.password)
    }

    fn chat_info(&self, chat_guid: &str, limit: Option<Duration>) -> Result<ChatInfo, RpcError> {
        let path = format!("api/v1/chat/{}", encode_segment(&self.names.of(chat_guid)));
        let url = format!("{}&with=participants", self.endpoint(&path)?);
        let body = self.get_json(&path, &url, limit)?;
        let data = body.get("data").unwrap_or(&Value::Null);
        let participants = data.get("participants").and_then(Value::as_array);
        Ok(ChatInfo {
            all_imessage: participants.is_some_and(|people| {
                !people.is_empty() && people.iter().all(|p| p["service"] == "iMessage")
            }),
            names_everyone: participants.is_some_and(|people| {
                let named = |p: &Value| p["address"].as_str().is_some_and(is_address);
                !people.is_empty() && people.iter().all(named)
            }),
            participants: participants
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("address").and_then(Value::as_str))
                .map(crate::event::normalize_handle)
                .filter(|h| !h.is_empty())
                .collect(),
            name: data
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }

    /// Who last added `who` to the chat, by address. `None` when nothing in it says so, such as for
    /// someone who was there from its start, and when this account did it.
    pub fn added_by(&self, chat_guid: &str, who: &str) -> Result<Option<String>, RpcError> {
        let path = format!("api/v1/chat/{}", encode_segment(&self.names.of(chat_guid)));
        let url = format!("{}&with=participants", self.endpoint(&path)?);
        let chat = self.get_json(&path, &url, None)?;
        let who = crate::event::normalize_handle(who);
        let address = |person: &Value| {
            let address = crate::event::normalize_handle(person["address"].as_str()?);
            (!address.is_empty()).then_some(address)
        };
        // Messages names whom it added by their row in its list of addresses.
        let Some(row) = (chat["data"]["participants"]
            .as_array()
            .into_iter()
            .flatten())
        .find(|person| address(person).as_ref() == Some(&who))
        .and_then(|person| person["originalROWID"].as_u64()) else {
            return Ok(None);
        };
        // Rows come newest first, and a later add is the one that counts.
        let ask = json!({
            "chatGuid": self.names.of(chat_guid),
            "where": [{
                "statement": "message.item_type = 1 AND message.group_action_type = 0 \
                              AND message.other_handle = :row",
                "args": {"row": row},
            }],
            "limit": 1,
        });
        let rows = self.query_messages(ask, false)?;
        let Some((_, added)) = rows.first() else {
            return Ok(None);
        };
        if added["otherHandle"].as_u64() != Some(row) {
            return Err(Self::unreadable_messages());
        }
        Ok((added["isFromMe"] != true)
            .then(|| address(&added["handle"]))
            .flatten())
    }

    /// Who shares their location in Find My, as BlueBubbles last heard
    /// (`GET api/v1/icloud/findmy/friends`). Empty on macOS 14 and later until BlueBubbles
    /// ships server #824. Never its `refresh`, which quits and reopens Find My.
    pub fn find_my_friends(&self, limit: Duration) -> Result<Vec<Value>, RpcError> {
        let path = "api/v1/icloud/findmy/friends";
        let mut body = self.get_json(path, &self.endpoint(path)?, Some(limit))?;
        Ok(match body["data"].take() {
            Value::Array(friends) => friends,
            _ => Vec::new(),
        })
    }

    /// The words of each message sent from this account to the chat after `after_ms`, by any of its
    /// machines, oldest first (`GET api/v1/chat/<guid>/message`). An error when not every row
    /// since then could be read: the oldest would be missing, and a chat that seems to show nothing
    /// gets the same message twice.
    pub fn sent_after(&self, chat_guid: &str, after_ms: u64) -> Result<Vec<String>, RpcError> {
        let path = format!(
            "api/v1/chat/{}/message",
            encode_segment(&self.names.of(chat_guid))
        );
        let (base, began) = (self.endpoint(&path)?, std::time::Instant::now());
        let mut rows: Vec<Value> = Vec::new();
        for page in 0.. {
            let left = SENT_AFTER_LIMIT
                .min(self.timeout)
                .saturating_sub(began.elapsed());
            if page == SENT_AFTER_PAGES || left.is_zero() {
                return Err(RpcError::new(
                    code::UNCONFIRMED,
                    "incomplete iMessage history",
                ));
            }
            let url = format!(
                "{base}&after={after_ms}&sort=DESC&limit={ROWS_PER_READ}&offset={}",
                page * ROWS_PER_READ
            );
            let mut body = self.get_json(&path, &url, Some(left))?;
            let Value::Array(found) = body["data"].take() else {
                return Err(Self::unreadable_messages());
            };
            let full = found.len() >= ROWS_PER_READ;
            // A message that came meanwhile moves rows onto the next page, where they come again.
            for row in found {
                if row["guid"].is_null() || rows.iter().all(|r| r["guid"] != row["guid"]) {
                    rows.push(row);
                }
            }
            if !full {
                break;
            }
        }
        // A tapback names the message it is on: it is no answer. Nor is one that never went out.
        let sent = rows.iter().filter(|m| {
            m["isFromMe"] == true
                && m["associatedMessageGuid"].is_null()
                && m["dateCreated"].as_u64().is_some_and(|at| at > after_ms)
                && !matches!(verdict_of(m), Some(Err(_)))
        });
        let words = |m: &Value| {
            // Messages puts this character where a picture or file is.
            let text = m["text"]
                .as_str()
                .unwrap_or_default()
                .replace('\u{fffc}', "");
            match text.trim() {
                "" => "(a picture, a file or words that can't be read)".to_string(),
                text => text.to_string(),
            }
        };
        let mut sent: Vec<String> = sent.map(words).collect();
        sent.reverse();
        Ok(sent)
    }

    /// A full page cannot establish that the match is unique. Keep the same read bound
    /// as catch-up, and include sends from the millisecond the intent was recorded.
    pub(crate) fn recovery_rows(
        &self,
        chat: &str,
        since: u64,
        limit: Duration,
    ) -> Result<Vec<Value>, RpcError> {
        let path = format!(
            "api/v1/chat/{}/message",
            encode_segment(&self.names.of(chat))
        );
        let url = format!(
            "{}&after={}&sort=DESC&limit={ROWS_PER_READ}&with=attachment",
            self.endpoint(&path)?,
            since.saturating_sub(1)
        );
        let mut body = self.get_json(&path, &url, Some(limit.min(self.timeout)))?;
        if body["status"] == 200
            && let Some(Value::Array(rows)) = body.get_mut("data").map(Value::take)
            && rows.len() < ROWS_PER_READ
            && complete_page(body.get("metadata"), rows.len())
        {
            return Ok(rows);
        }
        Err(RpcError::new(
            code::UNCONFIRMED,
            "incomplete iMessage history",
        ))
    }

    /// One message with the parts its webhook leaves out (`GET api/v1/message/<guid>?with=...`):
    /// `payloadData` is an app message's archive, decoded to JSON.
    pub fn fetch_message(&self, message_guid: &str, with: &str) -> Result<Value, RpcError> {
        let path = format!("api/v1/message/{}", encode_segment(message_guid));
        let url = format!("{}&with={with}", self.endpoint(&path)?);
        let mut body = handle_json_response(&path, self.agent.get(&url).call(), &self.password)?;
        Ok(body["data"].take())
    }

    /// The first bounded row window at or past `row`. Date ordering cannot select that window,
    /// so find its first row with existence queries before asking for the complete window.
    pub fn messages_from(&self, row: u64) -> Result<Vec<(u64, Value)>, RpcError> {
        let Some(candidate) = self.row_in_range(row, None, true)? else {
            return Ok(Vec::new());
        };
        let (mut low, mut high) = (row, candidate);
        while low < high {
            let mid = low + (high - low) / 2;
            if self.row_in_range(low, Some(mid), true)?.is_some() {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        self.message_window(
            low,
            low.saturating_add(ROWS_PER_READ as u64 - 1)
                .min(MAX_EXACT_ROW),
        )
    }

    /// All linked messages in a row interval that cannot contain more than a page.
    pub(crate) fn message_window(&self, row: u64, end: u64) -> Result<Vec<(u64, Value)>, RpcError> {
        if row > end {
            return Ok(Vec::new());
        }
        if end > MAX_EXACT_ROW || end - row >= ROWS_PER_READ as u64 {
            return Err(Self::unreadable_messages());
        }
        let mut rows = self.query_messages(
            json!({
                "where": [{
                    "statement": "message.ROWID >= :row AND message.ROWID <= :end",
                    "args": {"row": row, "end": end},
                }],
                "with": ["chat", "attachment"], "limit": ROWS_PER_READ,
            }),
            true,
        )?;
        if rows.iter().any(|(id, _)| *id < row || *id > end) {
            return Err(Self::unreadable_messages());
        }
        rows.sort_by_key(|(id, _)| *id);
        if rows.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Self::unreadable_messages());
        }
        Ok(rows)
    }

    /// The highest row, independent of the order of message dates.
    pub fn newest_row(&self) -> Result<Option<u64>, RpcError> {
        let Some(mut low) = self.row_in_range(0, None, false)? else {
            return Ok(None);
        };
        let mut step = 1u64;
        loop {
            let probe = low.saturating_add(step).min(MAX_EXACT_ROW);
            if probe == low {
                return Ok(Some(low));
            }
            if let Some(found) = self.row_in_range(probe, None, false)? {
                low = found;
                step = step.saturating_mul(2);
            } else {
                let mut high = probe - 1;
                while low < high {
                    let mid = low + (high - low).div_ceil(2);
                    if let Some(found) = self.row_in_range(mid, None, false)? {
                        low = found;
                    } else {
                        high = mid - 1;
                    }
                }
                return Ok(Some(low));
            }
        }
    }

    fn row_in_range(
        &self,
        row: u64,
        end: Option<u64>,
        linked: bool,
    ) -> Result<Option<u64>, RpcError> {
        if row > MAX_EXACT_ROW {
            return Err(Self::unreadable_messages());
        }
        let clause = match end {
            Some(end) => json!({
                "statement": "message.ROWID >= :row AND message.ROWID <= :end",
                "args": {"row": row, "end": end},
            }),
            None => json!({"statement": "message.ROWID >= :row", "args": {"row": row}}),
        };
        let mut ask = json!({"where": [clause], "limit": 1});
        if linked {
            ask["with"] = json!(["chat"]);
        }
        let rows = self.query_messages(ask, false)?;
        let found = rows.first().map(|(id, _)| *id);
        if rows.len() > 1 || found.is_some_and(|id| id < row || id > end.unwrap_or(MAX_EXACT_ROW)) {
            return Err(Self::unreadable_messages());
        }
        Ok(found)
    }

    fn query_messages(&self, ask: Value, complete: bool) -> Result<Vec<(u64, Value)>, RpcError> {
        let body = self.post_json("api/v1/message/query", &ask, None)?;
        Self::message_rows(body, &ask, complete)
    }

    fn message_rows(
        mut body: Value,
        ask: &Value,
        complete: bool,
    ) -> Result<Vec<(u64, Value)>, RpcError> {
        let Some(Value::Array(messages)) = body.get_mut("data").map(Value::take) else {
            return Err(Self::unreadable_messages());
        };
        let metadata = &body["metadata"];
        let count = messages.len() as u64;
        if body["status"] != 200
            || metadata["offset"].as_u64() != Some(0)
            || metadata["count"].as_u64() != Some(count)
            || metadata["limit"].as_u64() != ask["limit"].as_u64()
            || metadata["total"]
                .as_u64()
                .is_none_or(|total| total < count || (total > 0 && count == 0))
            || (complete && !complete_page(Some(metadata), messages.len()))
        {
            return Err(Self::unreadable_messages());
        }
        messages
            .into_iter()
            .map(|m| {
                let id = m["originalROWID"].as_u64()?;
                (id <= MAX_EXACT_ROW).then_some((id, m))
            })
            .collect::<Option<_>>()
            .ok_or_else(Self::unreadable_messages)
    }

    fn unreadable_messages() -> RpcError {
        RpcError::new(
            code::RETRYABLE,
            "BlueBubbles sent an unreadable message list",
        )
    }

    /// The URLs BlueBubbles posts its events to.
    pub fn webhooks(&self) -> Result<Vec<String>, RpcError> {
        let path = "api/v1/webhook";
        let url = self.endpoint(path)?;
        let body = handle_json_response(path, self.agent.get(&url).call(), &self.password)?;
        Ok(body["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["url"].as_str().map(str::to_string))
            .collect())
    }

    /// Asks BlueBubbles to post every event to `url`.
    pub fn register_webhook(&self, url: &str) -> Result<(), RpcError> {
        self.post_json(
            "api/v1/webhook",
            &json!({"url": url, "events": ["*"]}),
            None,
        )?;
        Ok(())
    }

    /// What Messages says of a text it was given, kept in the send health; `None` while it has
    /// said nothing.
    pub fn look_up_verdict(
        &self,
        guid: &str,
        limit: Option<Duration>,
    ) -> Result<Option<Verdict>, RpcError> {
        let path = format!("api/v1/message/{}", encode_segment(guid));
        let url = self.endpoint(&path)?;
        let body = self.get_json(&path, &url, limit)?;
        if !body["data"]["guid"].is_null() && body["data"]["guid"] != guid {
            return Err(RpcError::new(
                code::UNCONFIRMED,
                "the verdict is for another message",
            ));
        }
        let verdict = delivery_verdict(&body["data"]);
        if let Some(verdict) = &verdict {
            self.send_health.record_verdict(guid, verdict);
        }
        Ok(verdict)
    }

    fn read(&self, path: &str, limit: Option<Duration>) -> Result<Value, RpcError> {
        self.get_json(path, &self.endpoint(path)?, limit)
    }

    fn account(&self, limit: Option<Duration>) -> Result<Value, RpcError> {
        Ok(self.read("api/v1/icloud/account", limit)?["data"].take())
    }

    /// The addresses people reach this Messages account at, normalized, as last read. BlueBubbles
    /// needs its Private API to tell; none when it can't.
    pub fn own_handles(&self) -> Vec<String> {
        let mut own = lock(&self.own);
        own.refresh(now_ms(), || self.read_own_handles().ok());
        own.handles.clone()
    }

    fn read_own_handles(&self) -> Result<Vec<String>, RpcError> {
        let account = self.account(Some(OWN_HANDLES_LIMIT))?;
        let aliases = account["vetted_aliases"].as_array().into_iter().flatten();
        Ok(aliases
            .map(|alias| &alias["Alias"])
            .chain([&account["apple_id"], &account["active_alias"]])
            .filter_map(Value::as_str)
            .map(normalize_handle)
            .filter(|handle| !handle.is_empty())
            .collect())
    }

    /// The Mac user whose Messages has no iMessage account in use, so nothing goes out or comes
    /// in. `None` when one is, and when BlueBubbles can't tell: it needs its Private API for this.
    pub fn signed_out_user(&self) -> Option<String> {
        let account = self.account(None).ok()?;
        // Messages gives no account at all then. `server/info` still names the last one used.
        let none = |key: &str| account.get(key).is_some_and(Value::is_null);
        if !(none("apple_id") && none("active_alias")) {
            return None;
        }
        let info = self.read("api/v1/server/info", None).unwrap_or_default();
        let computer = info["data"]["computer_id"].as_str().unwrap_or_default();
        let user = computer.split('@').next().filter(|user| !user.is_empty());
        Some(user.unwrap_or("the Messages user").to_string())
    }

    pub fn check_health(&self) -> Result<(), RpcError> {
        let path = "api/v1/server/info";
        let url = self.endpoint(path)?;
        let _ = handle_json_response(path, self.agent.get(&url).call(), &self.password)?;
        Ok(())
    }
}

fn complete_page(metadata: Option<&Value>, count: usize) -> bool {
    let Some(meta) = metadata else { return true };
    let Some(fields) = meta.as_object() else {
        return false;
    };
    if fields.keys().any(|k| {
        !matches!(
            k.as_str(),
            "offset" | "count" | "hasMore" | "next" | "limit" | "total"
        )
    }) || fields.get("offset").is_some_and(|v| v.as_u64() != Some(0))
        || fields
            .get("count")
            .is_some_and(|v| v.as_u64() != Some(count as u64))
        || fields
            .get("hasMore")
            .is_some_and(|v| v.as_bool() != Some(false))
        || fields.get("next").is_some_and(|v| !v.is_null())
    {
        return false;
    }
    let limit = match fields.get("limit") {
        None => ROWS_PER_READ as u64,
        Some(v) => match v.as_u64() {
            Some(n) if n > 0 && n <= ROWS_PER_READ as u64 => n,
            _ => return false,
        },
    };
    match fields.get("total") {
        Some(v) => v.as_u64() == Some(count as u64) && count as u64 <= limit,
        None => (count as u64) < limit,
    }
}

fn encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Whether a BlueBubbles message was delivered. BlueBubbles doesn't pass on whether Messages has
/// only sent it, so one still on its way has no evidence.
pub(crate) fn has_delivery_evidence(message: &Value) -> bool {
    message["error"] == 0
        && (message["dateDelivered"].as_u64().is_some_and(|at| at > 0)
            || message["isDelivered"] == true)
}

/// A complete message must show clear delivery evidence. A flag without a time uses zero, so
/// finding it cannot date the delivery or prove that a newer unanswered send got through.
fn delivery_verdict(message: &Value) -> Option<Verdict> {
    match verdict_of(message) {
        Some(Err(error)) => Some(Err(error)),
        _ if has_delivery_evidence(message) => Some(Ok(message["dateDelivered"]
            .as_u64()
            .filter(|at| *at > 0)
            .unwrap_or(0))),
        _ => None,
    }
}

/// Messages' verdict in a BlueBubbles message: its error, or when it was delivered.
pub(crate) fn verdict_of(message: &Value) -> Option<Verdict> {
    match message["error"].as_i64() {
        Some(error) if error != 0 && !no_delivery_evidence(message) => None,
        Some(error) if error != 0 => Some(Err(format!(
            "Messages failed to send it after BlueBubbles accepted it (Messages error {error})"
        ))),
        _ => message["dateDelivered"].as_u64().map(Ok),
    }
}

fn no_delivery_evidence(message: &Value) -> bool {
    ["dateDelivered", "dateRead"]
        .iter()
        .all(|&k| message[k].is_null())
        && ["isSent", "isDelivered", "isRead"]
            .iter()
            .all(|&k| message[k].is_null() || message[k] == false)
}

fn message_response(
    path: &str,
    resp: Result<ureq::Response, ureq::Error>,
    password: &str,
    to: SendTo<'_>,
    temp: Option<&str>,
    server_info: impl FnOnce() -> Result<Value, RpcError>,
) -> Result<Value, Unsent> {
    let send = temp.map(|temp| (to.chat, temp));
    let mut timed_out = false;
    let reached = !matches!(&resp, Err(ureq::Error::Transport(t)) if never_connected(t));
    json_response(path, resp, password, send, || timed_out = true).map_err(|mut error| {
        let message_post = matches!(
            path,
            "api/v1/message/text" | "api/v1/message/attachment" | SEND_TOGETHER
        );
        let uncertain = timed_out || ((message_post || to.reply.is_some()) && error.is_retryable());
        if !uncertain || error.data.as_ref().is_some_and(|d| d["not_sent"] == true) {
            return Unsent {
                error,
                unanswered: false,
                reached,
            };
        }
        // Only report what the service said. A disconnected helper is
        // not proof of a crash, and neither proves non-delivery.
        if timed_out
            && server_info().is_ok_and(|info| {
                info["status"] == 200 && info["data"]["helper_connected"] == false
            })
        {
            error
                .message
                .push_str(". BlueBubbles reports its Messages helper is disconnected");
        }
        error.code = code::UNCONFIRMED;
        error
            .message
            .push_str(". Delivery is unknown. Check the chat before sending again.");
        Unsent {
            error,
            unanswered: timed_out,
            reached,
        }
    })
}

fn handle_json_response(
    path: &str,
    resp: Result<ureq::Response, ureq::Error>,
    password: &str,
) -> Result<Value, RpcError> {
    json_response(path, resp, password, None, || {})
}

fn json_response(
    path: &str,
    resp: Result<ureq::Response, ureq::Error>,
    password: &str,
    send: Option<(&str, &str)>,
    mut timeout: impl FnMut(),
) -> Result<Value, RpcError> {
    let (status, body) = match resp {
        Ok(r) => {
            let text = r.into_string().map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) {
                    timeout();
                    RpcError::new(
                        code::RETRYABLE,
                        format!("BlueBubbles request timed out on {path}"),
                    )
                } else {
                    RpcError::new(
                        code::RETRYABLE,
                        format!("BlueBubbles response read failed on {path}"),
                    )
                }
            })?;
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            let parsed = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
            match parsed.get("status").and_then(Value::as_u64) {
                Some(status @ 400..=599) => (status as u16, parsed),
                _ if send.is_some() && parsed["data"]["error"].as_i64().is_some_and(|n| n != 0) => {
                    return Err(RpcError::new(
                        code::UNCONFIRMED,
                        "BlueBubbles returned conflicting delivery evidence; check the chat",
                    ));
                }
                _ => return Ok(parsed),
            }
        }
        Err(ureq::Error::Status(status, r)) => {
            let body = error_body(r).unwrap_or(Value::Null);
            if send.is_some() && status == 500 && helper_refused_post(path, &body) {
                let mut error = response_error(path, status, &body, password, send);
                error.data = Some(json!({"not_sent": true}));
                return Err(error);
            }
            (status, body)
        }
        Err(ureq::Error::Transport(t)) => {
            if is_timeout_transport(&t) {
                timeout();
            }
            return Err(classify_transport(path, &t));
        }
    };
    if matches!(status, 408 | 504) {
        timeout();
    }
    Err(response_error(path, status, &body, password, send))
}

// BlueBubbles' MessageInterface checks the helper before dispatching any private API
// post. Only its exact send error proves this; a later health check says nothing about it.
fn helper_refused_post(path: &str, body: &Value) -> bool {
    let message = match path {
        "api/v1/message/text" | SEND_TOGETHER => "Message Send Error",
        "api/v1/message/attachment" => "Attachment Send Error",
        _ => return false,
    };
    *body
        == json!({
            "status": 500, "message": message,
            "error": {"type": "iMessage Error", "message": "iMessage Private API Helper is not connected!"}
        })
}

fn response_error(
    path: &str,
    status: u16,
    body: &Value,
    password: &str,
    send: Option<(&str, &str)>,
) -> RpcError {
    let detail = extract_json_error_detail(body, password);
    let mut error = classify_status(path, status, detail.as_deref());
    // A server without this route sent nothing. Its other refusals don't prove that: a 400 can
    // mean an earlier try is still going out.
    if path == SEND_TOGETHER && status == 404 {
        return send_separately(error);
    }
    // A gateway or server error alone doesn't say whether Messages took the post.
    let data = &body["data"];
    if let Some((chat, temp)) = send {
        let ours = names(&data["chatGuid"], chat)
            && data["tempGuid"] == temp
            && data["isFromMe"] == true
            && data["isSent"] == false;
        let rejected = matches!(verdict_of(data), Some(Err(_)));
        // BlueBubbles rejects unsupported text formatting before dispatch with a 400.
        let invalid_format =
            path == "api/v1/message/text" && status == 400 && no_delivery_evidence(data);
        if body["status"] == status && ours && (rejected || invalid_format) {
            error.data = Some(json!({"not_sent": true}));
        }
    }
    error
}

fn error_body(resp: ureq::Response) -> Option<Value> {
    let mut buf = Vec::new();
    if resp
        .into_reader()
        .take(MAX_ERROR_BODY_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

fn extract_json_error_detail(body: &Value, password: &str) -> Option<String> {
    let raw = body
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(Value::as_str))
        .or_else(|| body.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let secrets = if password.is_empty() {
        Vec::new()
    } else {
        vec![password.to_string()]
    };
    let clean = sanitize_error_message(raw, &secrets);
    // BlueBubbles says only "see attached message" when Messages itself refused to send. The
    // code Messages gave is on that message.
    let messages_error = body["data"]["error"].as_i64().filter(|code| *code != 0);
    Some(match messages_error {
        Some(code) => format!("{clean} (Messages error {code})"),
        None => clean,
    })
}

fn is_timeout_transport(t: &ureq::Transport) -> bool {
    let mut cur = std::error::Error::source(t);
    while let Some(err) = cur {
        if let Some(io_err) = err.downcast_ref::<std::io::Error>()
            && matches!(
                io_err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// The OS's reason under a transport failure (`Connection reset by peer`, `Broken pipe`), so a
/// failed send says why instead of only where.
fn transport_cause(t: &ureq::Transport) -> Option<String> {
    let mut cur = std::error::Error::source(t);
    let mut cause = None;
    while let Some(err) = cur {
        cause = Some(err.to_string());
        cur = err.source();
    }
    cause.map(|c| sanitize_error_message(&c, &[]))
}

fn never_connected(t: &ureq::Transport) -> bool {
    matches!(
        t.kind(),
        ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed
    )
}

fn classify_transport(path: &str, t: &ureq::Transport) -> RpcError {
    let mut err = classify_transport_kind(path, t);
    if never_connected(t) {
        err.data = Some(json!({"not_sent": true}));
    }
    if let Some(cause) = transport_cause(t) {
        err.message = format!("{}: {cause}", err.message);
    }
    err
}

fn classify_transport_kind(path: &str, t: &ureq::Transport) -> RpcError {
    if is_timeout_transport(t) {
        return RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles request timed out on {path}"),
        );
    }
    match t.kind() {
        ureq::ErrorKind::Dns => RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles DNS lookup failed on {path}"),
        ),
        ureq::ErrorKind::ConnectionFailed => RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles connection failed on {path}"),
        ),
        ureq::ErrorKind::Io => {
            RpcError::new(code::RETRYABLE, format!("BlueBubbles I/O error on {path}"))
        }
        ureq::ErrorKind::InvalidUrl | ureq::ErrorKind::UnknownScheme => RpcError::new(
            code::TERMINAL,
            format!("BlueBubbles invalid request URL on {path}"),
        ),
        _ => RpcError::new(
            code::RETRYABLE,
            format!("BlueBubbles request failed on {path}"),
        ),
    }
}

/// Whether BlueBubbles itself refused a download, as opposed to not being reached.
pub(crate) fn answered(e: &RpcError) -> bool {
    e.data.as_ref().is_some_and(|d| d["http_status"].is_u64())
}

fn classify_status(path: &str, status: u16, detail: Option<&str>) -> RpcError {
    let msg = match detail {
        Some(d) if !d.is_empty() => format!("BlueBubbles HTTP {status} on {path}: {d}"),
        _ => format!("BlueBubbles HTTP {status} on {path}"),
    };
    if status == 408 || status == 429 || status >= 500 {
        RpcError::new(code::RETRYABLE, msg)
    } else {
        RpcError::new(code::TERMINAL, msg)
    }
}

fn extract_guid(body: &Value) -> Option<String> {
    for candidate in [
        body.get("data").and_then(|d| d.get("guid")),
        body.get("data").and_then(|d| d.get("messageGuid")),
        body.get("guid"),
        body.get("messageGuid"),
    ] {
        if let Some(s) = candidate.and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    None
}

/// Maps a canonical reaction name (from `ouro-chat-sense`) to a BlueBubbles iMessage tapback.
pub fn canonical_to_tapback(name: &str) -> Option<&'static str> {
    let normalized = ouro_chat_sense::reaction::from_platform(name).unwrap_or(name);
    match normalized {
        "heart" | "love" => Some("love"),
        "thumbs_up" | "like" => Some("like"),
        "thumbs_down" | "dislike" => Some("dislike"),
        "laugh" => Some("laugh"),
        "emphasize" | "warning" => Some("emphasize"),
        "question" => Some("question"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_reports_a_disconnected_helper_but_only_an_explicit_error_reports_a_crash() {
        let to = SendTo::new("orchard", None, Instant::now(), 1);
        // #5119: classify synthetic replies, without making a healthy status lookup
        // race the send's short timeout or its smaller lookup budget.
        let reply = |status, body: Value| {
            let response = ureq::Response::new(status, "test reply", &body.to_string()).unwrap();
            ureq::Error::Status(status, response)
        };
        for info in [
            Ok(json!({"status":200,"data":{"helper_connected":false}})),
            Ok(json!({"status":200,"data":{"helper_connected":true}})),
            Err(RpcError::new(code::RETRYABLE, "status unavailable")),
        ] {
            let disconnected = info
                .as_ref()
                .is_ok_and(|v| v["data"]["helper_connected"] == false);
            let mut looked_up = false;
            let timeout = message_response(
                "api/v1/message/text",
                Err(reply(408, json!({"status":408}))),
                "test",
                to,
                Some("first"),
                || {
                    looked_up = true;
                    info
                },
            )
            .unwrap_err();
            assert!(timeout.unanswered);
            let timeout = timeout.error;
            assert!(looked_up);
            assert_eq!(timeout.code, code::UNCONFIRMED);
            assert_eq!(
                timeout.message.contains("helper is disconnected"),
                disconnected
            );
            assert!(
                timeout.message.contains("Delivery is unknown")
                    && !timeout.message.contains("crash")
            );
        }
        let crash = message_response(
            "api/v1/message/text",
            Err(reply(
                500,
                json!({"status":500,"error":{"message":"Messages crashed"}}),
            )),
            "test",
            to,
            Some("second"),
            || panic!("an explicit error must not be called a timeout"),
        )
        .unwrap_err();
        assert!(!crash.unanswered);
        let crash = crash.error;
        assert!(crash.message.contains("Messages crashed"));
        assert_eq!(crash.data, None);
    }

    #[test]
    fn an_attachment_refusal_before_handoff_must_be_for_the_upload() {
        let upload = "api/v1/message/attachment";
        let body = json!({
            "status":500, "message":"Attachment Send Error",
            "error":{"type":"iMessage Error","message":"iMessage Private API Helper is not connected!"}
        });
        let post = |path| {
            let response = ureq::Response::new(500, "Error", &body.to_string()).unwrap();
            json_response(
                path,
                Err(ureq::Error::Status(500, response)),
                "",
                Some(("chat", "temp")),
                || {},
            )
            .unwrap_err()
        };
        assert_eq!(post(upload).data, Some(json!({"not_sent": true})));
        assert!(post("api/v1/message/text").data.is_none());
        assert!(post("api/v1/message/edit").data.is_none());
    }

    #[test]
    fn a_shorter_request_budget_also_stops_the_tcp_connect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut api = BlueBubblesApi::new(BlueBubblesConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            password: "test".into(),
            allow_loopback_http: true,
            timeout: crate::DEFAULT_REQUEST_TIMEOUT,
        })
        .unwrap();
        // Inject an exhausted budget, not a slow network. Even if the response
        // times out, a connect made with the original budget reaches accept().
        let exhausted = Some(Duration::ZERO);
        assert!(api.read("api/v1/server/info", exhausted).is_err());
        assert!(api.look_up_verdict("receipt", exhausted).is_err());
        assert!(api.download("file", 4, exhausted).is_err());
        api.timeout = Duration::ZERO;
        assert!(api.reply_target("orchard", Some("bird")).is_err());
        assert!(api.set_typing("orchard", false).is_err());
        let reply = ReplyTarget("bird-one".into());
        let to = SendTo::new("orchard", Some(&reply), Instant::now(), 1);
        assert!(
            api.upload(to, b"note", "note.txt", "text/plain", "file")
                .is_err()
        );
        assert!(api.post_text(to, "note", &[], "caption").is_err());
        let mut connections = 0;
        loop {
            match listener.accept() {
                Ok(_) => connections += 1,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("could not check the loopback listener: {e}"),
            }
        }
        eprintln!("Connections accepted after the request budget expired: {connections}");
        assert_eq!(connections, 0);
    }

    #[test]
    fn own_addresses_outlive_a_read_that_names_nobody_which_is_soon_tried_again() {
        let mut own = OwnHandles::default();
        let named = |name: &str| Some(vec![name.to_string()]);
        own.refresh(1, || None);
        own.refresh(2, || unreachable!("asked again at once"));
        let asked = 1 + OWN_HANDLES_RETRY_MS;
        own.refresh(asked, || named("ada"));
        own.refresh(asked + OWN_HANDLES_RETRY_MS, || unreachable!("still fresh"));
        let stale = asked + OWN_HANDLES_TTL_MS;
        own.refresh(stale, || Some(Vec::new()));
        assert_eq!(own.handles, ["ada"]);
        own.refresh(stale + OWN_HANDLES_RETRY_MS, || named("eve"));
        assert_eq!(own.handles, ["eve"]);
    }
}
