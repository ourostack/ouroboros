//! Telegram Bot API HTTP client. Never includes the bot token in returned errors.

use ouro_sense_sdk::{RpcError, code};
use serde_json::{Value, json};
use std::cell::Cell;
use std::io::{self, Read};
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug, Clone)]
pub struct TelegramApiConfig {
    pub api_root: String,
    pub bot_token: String,
    pub allow_loopback_http: bool,
    pub timeout: Duration,
}

/// Where a message goes: a chat, its forum topic, and the message it quotes.
#[derive(Debug, Clone, Copy)]
pub struct Place<'a> {
    pub chat_id: &'a str,
    pub thread: Option<&'a str>,
    pub reply_to: Option<&'a str>,
}

impl Place<'_> {
    /// Omitting an invalid topic would send the message to the main chat.
    fn topic(&self) -> Result<Option<i64>, RpcError> {
        let Some(id) = self.thread else {
            return Ok(None);
        };
        let topic = id.parse::<i64>().ok()
            .filter(|topic| *topic > 0 && topic.to_string() == id)
            .ok_or_else(|| RpcError::new(code::TERMINAL,
                "invalid Telegram topic: copy the session id from `peek_session` or use the chat id alone for the main chat"))?;
        Ok(Some(topic))
    }
}

/// A file to upload.
#[derive(Debug, Clone, Copy)]
pub struct Upload<'a> {
    pub name: &'a str,
    pub mime: &'a str,
    pub bytes: &'a [u8],
}

/// How Telegram shows an uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadAs {
    Photo,
    Document,
}

// 15 s: #5533 2026-12-30, how long an upload may make no progress at all; a guess, not measured
const STALLED: Duration = Duration::from_secs(15);

// 60 s: slugger/telegram-inbound-files 2026-12-31, a download that brings nothing for this long is
// taken for dead. A proxy may fetch all 20 MB before it passes any on; a guess, not measured
const FILE_STALLED: Duration = Duration::from_secs(60);

/// How much of a request's body was handed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handed {
    Some,
    All,
    /// Its time ran out first.
    Late,
}

/// A request's body, which stops when its time is up.
struct Body<'a> {
    inner: Box<dyn Read + 'a>,
    left: usize,
    by: Instant,
    handed: &'a Cell<Handed>,
}

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left > 0 && Instant::now() >= self.by {
            self.handed.set(Handed::Late);
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = self.inner.read(buf)?;
        self.left = self.left.saturating_sub(n);
        if self.left == 0 {
            self.handed.set(Handed::All);
        }
        Ok(n)
    }
}

pub struct TelegramApi {
    root: Url,
    bot_token: String,
    agent: ureq::Agent,
}

impl TelegramApi {
    pub fn new(cfg: TelegramApiConfig) -> Result<Self, String> {
        let mut root = Url::parse(cfg.api_root.trim()).map_err(|e| format!("bad api root: {e}"))?;
        if cfg.bot_token.trim().is_empty() {
            return Err("Telegram bot token must not be empty".into());
        }
        match root.scheme() {
            "https" => {}
            "http" if cfg.allow_loopback_http => {
                let host = root.host_str().unwrap_or("");
                if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
                    return Err("plain http is allowed only on loopback".into());
                }
            }
            other => return Err(format!("unsupported scheme `{other}`")),
        }
        if !root.path().ends_with('/') {
            let p = format!("{}/", root.path());
            root.set_path(&p);
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(cfg.timeout)
            .timeout_read(cfg.timeout)
            .timeout(cfg.timeout)
            .redirects(0)
            .build();
        Ok(Self {
            root,
            bot_token: cfg.bot_token,
            agent,
        })
    }

    fn method_url(&self, method_name: &str) -> Url {
        let mut url = self.root.clone();
        let base_path = url.path().trim_end_matches('/');
        url.set_path(&format!("{base_path}/bot{}/{method_name}", self.bot_token));
        url
    }

    /// Where Telegram keeps the file `file_id` names, for [`TelegramApi::download`].
    pub fn file_path(&self, file_id: &str) -> Result<String, RpcError> {
        let file = self.call("getFile", &json!({"file_id": file_id}))?;
        let path = file["file_path"].as_str().map(str::to_string);
        path.ok_or_else(|| RpcError::new(code::TERMINAL, "Telegram didn't say where it is"))
    }

    /// `error` as anyone may read it: a proxy can answer with the address it was asked for.
    fn without_token(&self, error: RpcError) -> RpcError {
        RpcError {
            message: error.message.replace(&self.bot_token, "<bot token>"),
            ..error
        }
    }

    /// The content of the file at `file_path`. It may take any time as long as it keeps coming.
    pub fn download(&self, file_path: &str) -> Result<impl Read + use<>, RpcError> {
        let mut url = self.root.clone();
        let base_path = url.path().trim_end_matches('/');
        url.set_path(&format!(
            "{base_path}/file/bot{}/{file_path}",
            self.bot_token
        ));
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(FILE_STALLED)
            .timeout_read(FILE_STALLED)
            .redirects(0)
            .build();
        // Never the error's own text: it can hold the URL, and the URL holds the token.
        let (c, why) = match agent.get(url.as_str()).call() {
            Ok(r) if r.status() == 200 => return Ok(r.into_reader()),
            Ok(r) | Err(ureq::Error::Status(_, r)) => {
                let status = r.status();
                let passes = status == 429 || status >= 500;
                let c = if passes {
                    code::RETRYABLE
                } else {
                    code::TERMINAL
                };
                (c, format!("HTTP {status}"))
            }
            Err(ureq::Error::Transport(t)) => (code::RETRYABLE, t.kind().to_string()),
        };
        Err(RpcError::new(
            c,
            format!("downloading it from Telegram failed: {why}"),
        ))
    }

    pub fn call(&self, method_name: &str, body: &Value) -> Result<Value, RpcError> {
        let resp = self
            .agent
            .post(self.method_url(method_name).as_str())
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        let answer = match resp {
            Ok(r) => parse_envelope(method_name, &r.into_string().unwrap_or_default()),
            Err(ureq::Error::Status(status, r)) => {
                let desc = refusal(status, r);
                let c = if status == 429 || status >= 500 {
                    code::RETRYABLE
                } else {
                    code::TERMINAL
                };
                Err(refused(c, method_name, &desc))
            }
            Err(_) => Err(RpcError::new(
                code::RETRYABLE,
                format!("telegram {method_name}: transport failure"),
            )),
        };
        answer.map_err(|e| self.without_token(e))
    }

    /// Sends `text` into the chat, in forum topic `thread` when given, as a quoted reply to
    /// `reply_to` when given.
    pub fn send_message(
        &self,
        chat_id: &str,
        thread: Option<&str>,
        text: &str,
        reply_to: Option<&str>,
        inline_keyboard: Option<Value>,
    ) -> Result<String, RpcError> {
        let place = Place {
            chat_id,
            thread,
            reply_to,
        };
        let res = self.call("sendMessage", &text_payload(place, text, inline_keyboard)?)?;
        Ok(message_id(&res))
    }

    /// [`TelegramApi::send_message`] in at most `within`, with errors that mean what
    /// [`TelegramApi::send_file`]'s do.
    pub fn send_text(
        &self,
        place: Place<'_>,
        text: &str,
        inline_keyboard: Option<Value>,
        within: Duration,
    ) -> Result<String, RpcError> {
        let body = text_payload(place, text, inline_keyboard)?.to_string();
        self.post(
            "sendMessage",
            "application/json",
            Box::new(body.as_bytes()),
            body.len(),
            within,
            within,
        )
    }

    /// Uploads `file` as a message of its own and returns that message's id. `TERMINAL` and
    /// `RETRYABLE` mean it isn't there; `UNCONFIRMED` that it may be, so it must not be sent again.
    /// The file has `hand_over` to go up, and Telegram then has `answer` to say it has it.
    pub fn send_file(
        &self,
        place: Place<'_>,
        file: Upload<'_>,
        shown_as: UploadAs,
        hand_over: Duration,
        answer: Duration,
    ) -> Result<String, RpcError> {
        let (method_name, field) = match shown_as {
            UploadAs::Photo => ("sendPhoto", "photo"),
            UploadAs::Document => ("sendDocument", "document"),
        };
        let boundary = format!("ouro-{}", ouro_sense_sdk::random_token_hex(16));
        let mut head = String::new();
        let mut text_field = |name: &str, value: &str| {
            head.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        };
        text_field("chat_id", place.chat_id);
        if let Some(topic) = place.topic()? {
            text_field("message_thread_id", &topic.to_string());
        }
        if let Some(reply) = place.reply_to.and_then(|s| s.parse::<i64>().ok()) {
            text_field(
                "reply_parameters",
                &json!({"message_id": reply}).to_string(),
            );
        }
        head.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            header_safe(file.name),
            header_safe(file.mime),
        ));
        let tail = format!("\r\n--{boundary}--\r\n");
        let length = head.len() + file.bytes.len() + tail.len();
        self.post(
            method_name,
            &format!("multipart/form-data; boundary={boundary}"),
            Box::new(head.as_bytes().chain(file.bytes).chain(tail.as_bytes())),
            length,
            hand_over,
            answer,
        )
    }

    /// Posts something that must not arrive twice, and says which side of arriving it failed on.
    ///
    /// Each gets a connection of its own: on a reused one `ureq` puts no limit on a write, and an
    /// idle one Telegram has closed would look like a lost answer.
    fn post(
        &self,
        method_name: &str,
        content_type: &str,
        body: Box<dyn Read + '_>,
        length: usize,
        hand_over: Duration,
        answer: Duration,
    ) -> Result<String, RpcError> {
        // Zero means no limit to a socket.
        let answer = answer.max(Duration::from_millis(1));
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(hand_over.min(answer))
            .timeout_read(answer)
            .timeout_write(answer.min(STALLED))
            .max_idle_connections(0)
            .redirects(0)
            .build();
        let handed = Cell::new(Handed::Some);
        let resp = agent
            .post(self.method_url(method_name).as_str())
            .set("Content-Type", content_type)
            .set("Content-Length", &length.to_string())
            .send(Body {
                inner: body,
                left: length,
                by: Instant::now() + hand_over,
                handed: &handed,
            });
        let (c, why) = match resp {
            Ok(r) => {
                let raw = r.into_string().unwrap_or_default();
                return match serde_json::from_str::<Value>(&raw) {
                    Ok(v) if v["ok"] == true => Ok(message_id(&v["result"])),
                    _ => Err(RpcError::new(
                        code::UNCONFIRMED,
                        format!("telegram {method_name}: unreadable answer"),
                    )),
                };
            }
            Err(ureq::Error::Status(status, r)) => (
                match status {
                    429 => code::RETRYABLE,
                    400..=499 => code::TERMINAL,
                    _ => code::UNCONFIRMED,
                },
                refusal(status, r),
            ),
            // Never the error's own text: it can hold the URL, and the URL holds the token.
            Err(ureq::Error::Transport(t)) => match t.kind() {
                ureq::ErrorKind::Dns
                | ureq::ErrorKind::ConnectionFailed
                | ureq::ErrorKind::ProxyConnect => {
                    (code::RETRYABLE, "couldn't connect to Telegram".into())
                }
                // Telegram does nothing with a request it has only part of.
                _ => match handed.get() {
                    Handed::Late => (
                        code::RETRYABLE,
                        format!(
                            "the connection was too slow to send it in {} s",
                            hand_over.as_secs()
                        ),
                    ),
                    Handed::Some => (
                        code::RETRYABLE,
                        "the connection was lost before all of it was sent".into(),
                    ),
                    Handed::All => (code::UNCONFIRMED, "Telegram's answer didn't come".into()),
                },
            },
        };
        let error = RpcError::new(c, format!("telegram {method_name}: {why}"));
        Err(self.without_token(error))
    }

    pub fn edit_message_text(
        &self,
        chat_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), RpcError> {
        let mid = message_id
            .parse::<i64>()
            .map_err(|_| RpcError::new(code::TERMINAL, "invalid telegram message_id"))?;
        let payload = json!({
            "chat_id": parse_chat_id(chat_id),
            "message_id": mid,
            "text": text,
        });
        let _ = self.call("editMessageText", &payload)?;
        Ok(())
    }

    pub fn delete_message(&self, chat_id: &str, message_id: &str) -> Result<(), RpcError> {
        let mid = message_id
            .parse::<i64>()
            .map_err(|_| RpcError::new(code::TERMINAL, "invalid telegram message_id"))?;
        let _ = self.call(
            "deleteMessage",
            &json!({"chat_id": parse_chat_id(chat_id), "message_id": mid}),
        )?;
        Ok(())
    }

    pub fn pin_chat_message(&self, chat_id: &str, message_id: &str) -> Result<(), RpcError> {
        let mid = message_id
            .parse::<i64>()
            .map_err(|_| RpcError::new(code::TERMINAL, "invalid telegram message_id"))?;
        let _ = self.call(
            "pinChatMessage",
            &json!({"chat_id": parse_chat_id(chat_id), "message_id": mid, "disable_notification": true}),
        )?;
        Ok(())
    }

    pub fn send_typing(&self, chat_id: &str) -> Result<(), RpcError> {
        let _ = self.call(
            "sendChatAction",
            &json!({"chat_id": parse_chat_id(chat_id), "action": "typing"}),
        )?;
        Ok(())
    }

    pub fn set_message_reaction(
        &self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), RpcError> {
        let mid = message_id
            .parse::<i64>()
            .map_err(|_| RpcError::new(code::TERMINAL, "invalid telegram message_id"))?;
        let _ = self.call(
            "setMessageReaction",
            &json!({
                "chat_id": parse_chat_id(chat_id),
                "message_id": mid,
                "reaction": [{"type": "emoji", "emoji": emoji}],
            }),
        )?;
        Ok(())
    }

    pub fn answer_callback_query(&self, callback_query_id: &str, text: Option<&str>) {
        let mut payload = json!({"callback_query_id": callback_query_id});
        if let (Some(t), Some(obj)) = (text, payload.as_object_mut()) {
            obj.insert("text".into(), json!(t));
        }
        let _ = self.call("answerCallbackQuery", &payload);
    }

    pub fn get_updates(&self, offset: u64, timeout_secs: u64) -> Result<Vec<Value>, RpcError> {
        let payload = json!({
            "offset": offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "edited_message", "message_reaction", "callback_query"],
        });
        let res = self.call("getUpdates", &payload)?;
        Ok(res.as_array().cloned().unwrap_or_default())
    }
}

fn text_payload(
    place: Place<'_>,
    text: &str,
    inline_keyboard: Option<Value>,
) -> Result<Value, RpcError> {
    let mut payload = json!({
        "chat_id": parse_chat_id(place.chat_id),
        "text": text,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(topic) = place.topic()? {
            obj.insert("message_thread_id".into(), json!(topic));
        }
        if let Some(reply) = place.reply_to.and_then(|s| s.parse::<i64>().ok()) {
            obj.insert("reply_parameters".into(), json!({"message_id": reply}));
        }
        if let Some(kb) = inline_keyboard {
            obj.insert("reply_markup".into(), json!({"inline_keyboard": kb}));
        }
    }
    Ok(payload)
}

fn message_id(result: &Value) -> String {
    result
        .get("message_id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_default()
}

/// Telegram's own words for a refusal, or its status when it gave none.
fn refusal(status: u16, r: ureq::Response) -> String {
    let text = r.into_string().unwrap_or_default();
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["description"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("HTTP {status}"))
}

/// `value` as it can stand inside a quoted header parameter.
fn header_safe(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '"' => '\'',
            '\\' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

fn parse_chat_id(raw: &str) -> Value {
    if let Ok(n) = raw.parse::<i64>() {
        json!(n)
    } else {
        json!(raw)
    }
}

fn parse_envelope(method_name: &str, raw: &str) -> Result<Value, RpcError> {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| {
        RpcError::new(
            code::RETRYABLE,
            format!("telegram {method_name}: invalid json"),
        )
    })?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(parsed.get("result").cloned().unwrap_or(Value::Null));
    }
    let err_code = parsed
        .get("error_code")
        .and_then(Value::as_i64)
        .unwrap_or(500);
    let desc = parsed
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("unknown telegram error");
    let c = if err_code == 429 || err_code >= 500 {
        code::RETRYABLE
    } else {
        code::TERMINAL
    };
    Err(refused(c, method_name, desc))
}

/// Only a message's first part quotes, so when the quoted message is gone nothing of it was sent.
fn refused(code: i64, method_name: &str, desc: &str) -> RpcError {
    let mut error = RpcError::new(code, format!("telegram {method_name}: {desc}"));
    if desc.contains("message to be replied not found") {
        error.data = Some(json!({"nothing_sent": true}));
    }
    error
}
