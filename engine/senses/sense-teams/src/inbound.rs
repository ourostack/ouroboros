//! Activity to Sense Protocol inbound conversion, including attachment staging.

use crate::activity::{
    Activity, Quoted, host_and_port, is_forbidden_ip, is_trusted_teams_media_host, origin_of,
    parse_rfc3339_ms, url_allowed,
};
use crate::card::choice_from_value;
use crate::hub::{Hub, StoredConversationRef, write_atomic};
use crate::smiley;
use crate::token::TokenProvider;
use ouro_chat_sense::reaction::from_platform;
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const TRANSPORT: &str = "teams";
const FILE_DOWNLOAD_INFO: &str = "application/vnd.microsoft.teams.file.download.info";

/// A stable per-activity key: the activity id when present, else a hash of what identifies it.
pub fn activity_key(act: &Activity) -> String {
    match act.id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => {
            let mut h = Sha256::new();
            for part in [
                act.conversation.id.as_str(),
                act.from.id.as_str(),
                act.timestamp.as_deref().unwrap_or(""),
                act.kind.as_str(),
                act.reply_to_id.as_deref().unwrap_or(""),
            ] {
                h.update(part.as_bytes());
                h.update([0]);
            }
            let digest = h.finalize();
            let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
            format!("anon-{hex}")
        }
    }
}

pub fn idempotency_key(act: &Activity) -> String {
    if act.kind == "messageReaction" {
        // Teams reuses the reacted message's activity `id` for `messageReaction` activities, so
        // distinguish reactions by sender, added reaction set, and timestamp while still deduping
        // identical webhook retries.
        let mut names: Vec<String> = act
            .reactions_added
            .iter()
            .map(|r| r.kind.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        names.sort();
        let mut h = Sha256::new();
        h.update(act.sender_id().as_bytes());
        h.update([0]);
        h.update(act.reply_to_id.as_deref().unwrap_or("").as_bytes());
        h.update([0]);
        h.update(act.timestamp.as_deref().unwrap_or("").as_bytes());
        h.update([0]);
        for name in &names {
            h.update(name.as_bytes());
            h.update([0]);
        }
        let digest = h.finalize();
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        return format!(
            "teams:{}:{}:rxn-{hex}",
            act.conversation.id,
            activity_key(act)
        );
    }
    format!("teams:{}:{}", act.conversation.id, activity_key(act))
}

/// Builds the inbound event for a verified activity, or `None` when it carries nothing the
/// agent should see (typing, conversation updates, empty messages, self echoes, removed reactions).
pub fn build_inbound(
    act: &Activity,
    hub: &Hub,
    now_ms: u64,
    attachments: Vec<AttachmentRef>,
    attachment_errors: Vec<Value>,
) -> Option<InboundParams> {
    if act.conversation.id.is_empty() || act.sender_id().is_empty() {
        return None;
    }
    if !act.recipient.id.is_empty() && act.from.id == act.recipient.id {
        return None;
    }
    let conv = act.conversation.id.as_str();
    let mut thread_id = None;
    let mut reply_to = None;
    let blocks = match act.kind.as_str() {
        "message" => {
            (thread_id, reply_to) = placement(act);
            message_blocks(act, hub, &attachments, &attachment_errors)?
        }
        "messageReaction" => {
            let target = act
                .reply_to_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| act.id.as_deref().map(str::trim).filter(|s| !s.is_empty()))?
                .to_string();
            let blocks: Vec<ContentBlock> = act
                .reactions_added
                .iter()
                .filter_map(|r| {
                    let trimmed = r.kind.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    Some(ContentBlock::Reaction {
                        target_external_id: target.clone(),
                        name: from_platform(trimmed)
                            .map_or_else(|| trimmed.to_string(), str::to_string),
                    })
                })
                .collect();
            if blocks.is_empty() {
                return None;
            }
            blocks
        }
        "invoke" => {
            let data = act.value.get("action").and_then(|a| a.get("data"))?;
            vec![approval_block(data, hub, conv)?]
        }
        _ => return None,
    };
    let mut meta = json!({
        "message_id": activity_key(act),
        "bot_mentioned": act.bot_mentioned(),
        "member_id": act.from.id,
    });
    if let Some(t) = &act.conversation.conversation_type {
        meta["conversation_type"] = Value::from(t.clone());
    }
    if let Some(t) = act.tenant_id() {
        meta["tenant_id"] = Value::from(t);
    }
    if let Some(n) = &act.from.name {
        meta["sender_name"] = Value::from(n.clone());
    }
    if let Some(r) = reply_to {
        meta["reply_to"] = r;
    }
    // Another machine of the agent that takes this message over was never in the chat.
    if let Some(r) = hub.conversation(conv) {
        meta["route"] = json!(StoredConversationRef::of(&r, act.tenant_id()));
    }
    if act.kind == "message"
        && (!attachments.is_empty() || !attachment_errors.is_empty())
        && act.clean_text().is_empty()
        && matches!(blocks.as_slice(), [ContentBlock::Text { .. }])
    {
        meta["attachment_placeholder"] = json!(true);
    }
    if !attachment_errors.is_empty() {
        meta["attachment_errors"] = Value::Array(attachment_errors);
    }
    Some(InboundParams {
        idempotency_key: idempotency_key(act),
        transport: TRANSPORT.into(),
        conversation_id: conv.to_string(),
        thread_id,
        sender_external_id: act.sender_id().to_string(),
        sent_at: act
            .timestamp
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .unwrap_or(now_ms),
        content_blocks: blocks,
        attachments,
        transport_meta: meta,
    })
}

/// Where a message sits, as a thread id and the `transport_meta.reply_to` it answers.
///
/// A channel post belongs to its thread, keyed by the thread's root message
/// (`channelData.replyChain.id`, else the older `replyToId`). A chat, one-on-one or group, is one
/// continuous conversation: a quoted or in-thread reply stays in it, and the message it answers
/// travels as `reply_to` so the agent sees what was quoted without a new session starting.
fn placement(act: &Activity) -> (Option<String>, Option<Value>) {
    let quoted = act.quoted().map(|q| quote_meta(act, &q));
    if act.is_channel() {
        let root = act
            .reply_chain_id()
            .or_else(|| act.reply_to_id.clone().filter(|id| !id.trim().is_empty()));
        return (root, quoted);
    }
    let answered = quoted.or_else(|| chat_reply_ref(act).map(|id| json!({ "message_id": id })));
    (None, answered)
}

/// The message a chat message answers when it carries no quote: a plain numeric `replyToId`
/// (an encrypted one names no message), else the root of the thread it was written in.
fn chat_reply_ref(act: &Activity) -> Option<String> {
    let numeric = |id: &str| id != "0" && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    act.reply_to_id
        .as_deref()
        .map(str::trim)
        .filter(|id| numeric(id))
        .map(str::to_string)
        .or_else(|| {
            act.reply_chain_id()
                .filter(|root| act.id.as_deref() != Some(root.as_str()))
        })
}

/// `transport_meta.reply_to` for a quoted reply: the quoted message's id, what it said, and who
/// wrote it (`from_me` for the bot's own messages, else the author's id as inbound senders
/// carry it).
fn quote_meta(act: &Activity, q: &Quoted) -> Value {
    let mut r = json!({ "message_id": q.message_id });
    if let Some(text) = &q.preview {
        r["text"] = Value::from(text.clone());
    }
    if let Some(name) = &q.sender_name {
        r["sender_name"] = Value::from(name.clone());
    }
    if let Some(id) = q.sender_id.as_deref() {
        if !act.recipient.id.is_empty() && id == act.recipient.id {
            r["from_me"] = Value::from(true);
        } else {
            // Teams names chat members by MRI (`8:orgid:<AAD object id>`); inbound senders are
            // their AAD object id, so the host can tell when someone quoted themselves.
            let author = if id == act.from.id {
                act.sender_id()
            } else {
                id.strip_prefix("8:orgid:").unwrap_or(id)
            };
            r["from_me"] = Value::from(false);
            r["sender_external_id"] = Value::from(author);
        }
    }
    r
}

/// A card button press, checked against the card this sense sent when it can be (see
/// [`Hub::take_pressed`]); an unmatched press still goes to the host, which answers it.
fn approval_block(data: &Value, hub: &Hub, conv: &str) -> Option<ContentBlock> {
    let pressed = choice_from_value(data)?;
    let c = hub.take_pressed(conv, &pressed).unwrap_or(pressed);
    Some(ContentBlock::ApprovalAnswer {
        request_id: c.action_id,
        digest: c.digest,
        decision: c.decision,
    })
}

fn message_blocks(
    act: &Activity,
    hub: &Hub,
    attachments: &[AttachmentRef],
    errors: &[Value],
) -> Option<Vec<ContentBlock>> {
    // A card is answered by the words alone, whatever smiley they add.
    let typed = act.typed_text();
    let bare = typed.trim_matches(|c: char| c.is_ascii_punctuation());
    let answers = ["1", "2", "approve", "deny"]
        .iter()
        .any(|answer| bare.eq_ignore_ascii_case(answer));
    let text = if answers { typed } else { act.clean_text() };
    if text.is_empty() && act.value.is_object() {
        return Some(vec![approval_block(&act.value, hub, &act.conversation.id)?]);
    }
    if let Ok(n) = text.parse::<usize>()
        && let Some(c) = hub.take_option(&act.conversation.id, n)
    {
        return Some(vec![ContentBlock::ApprovalAnswer {
            request_id: c.action_id,
            digest: c.digest,
            decision: c.decision,
        }]);
    }
    if !text.is_empty() {
        return Some(vec![ContentBlock::Text { text }]);
    }
    if !attachments.is_empty() {
        return Some(vec![ContentBlock::Text {
            text: "[attachment]".into(),
        }]);
    }
    if !errors.is_empty() {
        return Some(vec![ContentBlock::Text {
            text: "[attachment could not be fetched]".into(),
        }]);
    }
    None
}

/// One downloadable attachment of an activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub url: String,
    pub name: String,
    pub mime: String,
    /// Inline images live behind the connector / Teams media hosts and need the bot token;
    /// file downloads carry their own pre-authorized URL.
    pub needs_bot_token: bool,
}

pub fn candidates(act: &Activity) -> Vec<Candidate> {
    let service_origin = origin_of(&act.service_url);
    let mut out = Vec::new();
    let mut seen_urls = HashSet::new();
    // Teams sends a smiley's picture too; the text already says it.
    let smileys: HashSet<String> = act.html().flat_map(smiley::folders).collect();
    for (i, a) in act.attachments.iter().enumerate() {
        let name = a.name.clone().unwrap_or_else(|| format!("attachment-{i}"));
        let ct = normalize_mime(&a.content_type);
        if ct == FILE_DOWNLOAD_INFO {
            let Some(url) = a.content.get("downloadUrl").and_then(Value::as_str) else {
                continue;
            };
            let file_type = a
                .content
                .get("fileType")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| Path::new(&name).extension().and_then(|e| e.to_str()))
                .unwrap_or("");
            let mime = mime_for_extension(file_type).to_string();
            if seen_urls.insert(url.to_string()) {
                out.push(Candidate {
                    url: url.into(),
                    name,
                    mime,
                    needs_bot_token: false,
                });
            }
        } else if !ct.starts_with("text/html")
            && !ct.starts_with("application/vnd.microsoft.card")
            && let Some(url) = a.content_url.as_deref().filter(|u| !u.is_empty())
            && !smileys.contains(smiley::folder(url))
            && seen_urls.insert(url.to_string())
        {
            let needs_bot_token = (service_origin.is_some() && origin_of(url) == service_origin)
                || is_trusted_teams_media_host(url);
            out.push(Candidate {
                url: url.into(),
                name,
                mime: ct,
                needs_bot_token,
            });
        }
    }
    // Some Teams clients embed pasted inline images only as `<img src="...">` inside a `text/html`
    // attachment. Extract trusted Teams/service-origin image URLs without duplicating ones already
    // declared in explicit attachments.
    for (i, html) in act.html().enumerate() {
        for (j, url) in smiley::img_srcs(html).enumerate() {
            let trusted = (service_origin.is_some() && origin_of(&url) == service_origin)
                || is_trusted_teams_media_host(&url);
            if trusted && !smileys.contains(smiley::folder(&url)) && seen_urls.insert(url.clone()) {
                out.push(Candidate {
                    url,
                    name: format!("inline-image-{i}-{j}"),
                    mime: "image/*".into(),
                    needs_bot_token: true,
                });
            }
        }
    }
    out
}

fn normalize_mime(raw: &str) -> String {
    let base = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpg" => "image/jpeg".into(),
        _ => base,
    }
}

/// The type the bytes show, so Teams' wildcard `image/*` or a mislabeled attachment reaches
/// the agent with its true type.
fn detect_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    ouro_sense_sdk::media::sniff_mime(&bytes[..bytes.len().min(16)])
}

fn mime_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        other => {
            ouro_sense_sdk::media::mime_for_extension(other).unwrap_or("application/octet-stream")
        }
    }
}

#[derive(Debug, Clone)]
pub struct StagerConfig {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub allow_loopback_http: bool,
}

impl StagerConfig {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            max_bytes: 10 * 1024 * 1024,
            allow_loopback_http: false,
        }
    }
}

/// What of an activity's files could not be fetched.
#[derive(Debug, Default)]
pub struct NotStaged {
    pub errors: Vec<Value>,
    /// Whether an error may be gone at the next try, such as no network just after a start.
    pub may_pass: bool,
}

struct NotFetched {
    reason: String,
    may_pass: bool,
}

impl NotFetched {
    fn for_now(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            may_pass: true,
        }
    }
}

impl From<String> for NotFetched {
    fn from(reason: String) -> Self {
        Self {
            reason,
            may_pass: false,
        }
    }
}

impl From<&str> for NotFetched {
    fn from(reason: &str) -> Self {
        reason.to_string().into()
    }
}

pub struct Stager {
    cfg: StagerConfig,
    tokens: Arc<dyn TokenProvider>,
}

struct PinnedResolver {
    addrs: Vec<std::net::SocketAddr>,
}

impl ureq::Resolver for PinnedResolver {
    fn resolve(&self, _netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
        Ok(self.addrs.clone())
    }
}

impl Stager {
    pub fn new(cfg: StagerConfig, tokens: Arc<dyn TokenProvider>) -> Self {
        Self { cfg, tokens }
    }

    /// Where messages wait for the host. No activity's own folder starts with a dot.
    pub(crate) fn waiting_dir(&self) -> PathBuf {
        self.cfg.dir.join(".waiting")
    }

    /// Downloads each candidate that isn't in `fetched` yet, by its place, and adds it there;
    /// failures become structured errors rather than disappearing.
    pub fn stage(&self, act: &Activity, fetched: &mut BTreeMap<usize, AttachmentRef>) -> NotStaged {
        let key = sanitize(&activity_key(act), 48);
        let mut not_staged = NotStaged::default();
        for (i, c) in candidates(act).into_iter().enumerate() {
            if fetched.contains_key(&i) {
                continue;
            }
            match self.fetch(&key, i, &c) {
                Ok(r) => {
                    fetched.insert(i, r);
                }
                Err(e) => {
                    let error = json!({"name": c.name, "reason": e.reason});
                    not_staged.errors.push(error);
                    not_staged.may_pass |= e.may_pass;
                }
            }
        }
        not_staged
    }

    /// The type the bytes show, else the first named one (response, then Teams, then the
    /// name's extension). A named type whose bytes have a signature must show it.
    fn resolve_mime(
        &self,
        declared: &str,
        response_ct: Option<&str>,
        name: &str,
        body: &[u8],
    ) -> Result<String, String> {
        if let Some(sniffed) = detect_mime_from_bytes(body) {
            return Ok(sniffed.to_string());
        }
        let named = |m: &str| !m.is_empty() && m != "application/octet-stream";
        let response = response_ct.map(normalize_mime).filter(|m| named(m));
        let claimed = response
            .or_else(|| named(declared).then(|| declared.to_string()))
            .unwrap_or_else(|| {
                let ext = Path::new(name).extension().and_then(|e| e.to_str());
                mime_for_extension(ext.unwrap_or_default()).to_string()
            });
        // Teams' `image/*` wildcard, or a type whose bytes always show it, that the bytes don't.
        let signed = [
            "image/*",
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "image/heic",
        ];
        if signed.contains(&claimed.as_str()) || claimed == "application/pdf" {
            return Err(format!("its content is not the {claimed} it claims to be"));
        }
        Ok(claimed)
    }

    fn fetch(&self, key: &str, index: usize, c: &Candidate) -> Result<AttachmentRef, NotFetched> {
        use std::net::ToSocketAddrs;
        let declared = normalize_mime(&c.mime);
        if !url_allowed(&c.url, self.cfg.allow_loopback_http) {
            return Err("attachment url is not allowed".into());
        }
        let (host, port) =
            host_and_port(&c.url).ok_or_else(|| "attachment url has invalid host".to_string())?;
        let addrs: Vec<std::net::SocketAddr> = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|_| NotFetched::for_now("attachment host resolution failed"))?
            .collect();
        if addrs.is_empty() {
            return Err("attachment host returned no addresses".into());
        }
        for addr in &addrs {
            let allowed = (self.cfg.allow_loopback_http && addr.ip().is_loopback())
                || !is_forbidden_ip(addr.ip());
            if !allowed {
                return Err("attachment url resolved to forbidden address".into());
            }
        }
        let agent = ureq::AgentBuilder::new()
            .resolver(PinnedResolver { addrs })
            .timeout(Duration::from_secs(60))
            .redirects(0)
            .build();
        let mut refreshed = false;
        let resp = loop {
            let mut req = agent.get(&c.url);
            if c.needs_bot_token {
                let token = self
                    .tokens
                    .token()
                    .map_err(|e| NotFetched::for_now(format!("no bot token: {e}")))?;
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            match req.call() {
                Ok(r) => break r,
                Err(ureq::Error::Status(401, _)) if c.needs_bot_token && !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate();
                }
                Err(ureq::Error::Status(code, _)) => {
                    return Err(NotFetched {
                        reason: format!("download answered HTTP {code}"),
                        may_pass: matches!(code, 408 | 425 | 429 | 500..),
                    });
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(NotFetched::for_now(format!(
                        "download failed: {}",
                        t.kind()
                    )));
                }
            }
        };
        let response_ct = resp.header("Content-Type").map(str::to_string);
        if resp
            .header("Content-Length")
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > self.cfg.max_bytes)
        {
            return Err(format!("larger than {} bytes", self.cfg.max_bytes).into());
        }
        let mut body = Vec::new();
        resp.into_reader()
            .take(self.cfg.max_bytes.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|e| NotFetched::for_now(format!("download failed: {}", e.kind())))?;
        let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
        if size > self.cfg.max_bytes {
            return Err(format!("larger than {} bytes", self.cfg.max_bytes).into());
        }
        let mime = self.resolve_mime(&declared, response_ct.as_deref(), &c.name, &body)?;
        let staged_name = ensure_extension(&c.name, &mime);
        let dir = self.cfg.dir.join(key);
        let path = dir.join(format!("{index}-{}", sanitize(&staged_name, 80)));
        // Whole or not at all: after a restart the agent may be reading the copy already there.
        write_atomic(&path, &body)
            .map_err(|e| NotFetched::for_now(format!("staging failed: {}", e.kind())))?;
        Ok(AttachmentRef {
            handle: format!("attachment:teams:{key}-{index}"),
            mime,
            bytes: size,
            name: Some(staged_name),
            path: Some(path.to_string_lossy().into_owned()),
        })
    }
}

fn ensure_extension(name: &str, mime: &str) -> String {
    if Path::new(name).extension().is_some() {
        return name.to_string();
    }
    match ouro_sense_sdk::media::extension_for_mime(mime) {
        "bin" => name.to_string(),
        ext => format!("{name}.{ext}"),
    }
}

fn sanitize(s: &str, max: usize) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect();
    let cleaned = cleaned.trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}
