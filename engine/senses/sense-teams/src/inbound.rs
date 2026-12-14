//! Activity to Sense Protocol inbound conversion, including attachment staging.

use crate::activity::{
    Activity, Quoted, host_and_port, is_forbidden_ip, is_trusted_teams_media_host, origin_of,
    parse_rfc3339_ms, url_allowed,
};
use crate::card::choice_from_value;
use crate::hub::Hub;
use crate::token::TokenProvider;
use ouro_chat_sense::reaction::from_platform;
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const TRANSPORT: &str = "teams";
const FILE_DOWNLOAD_INFO: &str = "application/vnd.microsoft.teams.file.download.info";

/// Media types the sense will stage by default.
pub const DEFAULT_MIME_ALLOWLIST: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "application/pdf",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/json",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
];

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
        "activity_id": activity_key(act),
        "bot_mentioned": act.bot_mentioned(),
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
    let text = act.clean_text();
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
    for (i, a) in act.attachments.iter().enumerate() {
        if !normalize_mime(&a.content_type).starts_with("text/html") {
            continue;
        }
        let Some(html) = a.content.as_str() else {
            continue;
        };
        for (j, url) in extract_html_img_srcs(html).into_iter().enumerate() {
            let trusted = (service_origin.is_some() && origin_of(&url) == service_origin)
                || is_trusted_teams_media_host(&url);
            if trusted && seen_urls.insert(url.clone()) {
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

/// Sniffs concrete image/PDF MIME types from magic bytes so Teams' wildcard `image/*` or
/// mislabeled inline attachments reach the vision pipeline with accurate MIME types.
pub fn detect_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"%PDF") {
        Some("application/pdf")
    } else {
        None
    }
}

fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "application/pdf" => Some("pdf"),
        _ => None,
    }
}

fn mime_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

fn extract_html_img_srcs(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find("<img") {
        let tag_start = offset + rel;
        let Some(tag_end_rel) = lower[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + tag_end_rel;
        let tag_orig = &html[tag_start..tag_end];
        let tag_lower = &lower[tag_start..tag_end];
        if let Some(src_rel) = find_attr_value(tag_orig, tag_lower, "src") {
            let unescaped = src_rel.replace("&amp;", "&");
            if !unescaped.is_empty() {
                urls.push(unescaped);
            }
        }
        offset = tag_end + 1;
    }
    urls
}

fn find_attr_value(tag_orig: &str, tag_lower: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=");
    let mut start = 0;
    while let Some(rel) = tag_lower[start..].find(&needle) {
        let pos = start + rel;
        let boundary_ok = pos == 0 || tag_lower.as_bytes()[pos - 1].is_ascii_whitespace();
        let val_start = pos + needle.len();
        if boundary_ok && val_start < tag_orig.len() {
            let rest = &tag_orig[val_start..];
            if let Some(quoted) = rest.strip_prefix('"') {
                if let Some(end) = quoted.find('"') {
                    return Some(quoted[..end].trim().to_string());
                }
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                if let Some(end) = quoted.find('\'') {
                    return Some(quoted[..end].trim().to_string());
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                return Some(rest[..end].trim().to_string());
            }
        }
        start = val_start;
    }
    None
}

#[derive(Debug, Clone)]
pub struct StagerConfig {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub allowed_mimes: Vec<String>,
    pub allow_loopback_http: bool,
}

impl StagerConfig {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            max_bytes: 10 * 1024 * 1024,
            allowed_mimes: DEFAULT_MIME_ALLOWLIST.iter().map(|s| (*s).into()).collect(),
            allow_loopback_http: false,
        }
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

    /// Downloads each candidate; failures become structured errors rather than disappearing.
    pub fn stage(&self, act: &Activity) -> (Vec<AttachmentRef>, Vec<Value>) {
        let key = sanitize(&activity_key(act), 48);
        let mut refs = Vec::new();
        let mut errors = Vec::new();
        for (i, c) in candidates(act).into_iter().enumerate() {
            match self.fetch(&key, i, &c) {
                Ok(r) => refs.push(r),
                Err(reason) => errors.push(json!({"name": c.name, "reason": reason})),
            }
        }
        (refs, errors)
    }

    fn mime_allowed(&self, mime: &str) -> bool {
        self.cfg
            .allowed_mimes
            .iter()
            .any(|m| m.eq_ignore_ascii_case(mime))
    }

    fn precheck_allowed(&self, declared: &str, name: &str) -> bool {
        if self.mime_allowed(declared) {
            return true;
        }
        if declared == "image/*" {
            return self
                .cfg
                .allowed_mimes
                .iter()
                .any(|m| m.to_ascii_lowercase().starts_with("image/"));
        }
        if (declared.is_empty() || declared == "application/octet-stream")
            && let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str())
        {
            let guessed = mime_for_extension(ext);
            return self.mime_allowed(guessed);
        }
        false
    }

    fn resolve_mime(
        &self,
        declared: &str,
        response_ct: Option<&str>,
        name: &str,
        body: &[u8],
    ) -> Result<String, String> {
        if let Some(sniffed) = detect_mime_from_bytes(body) {
            if self.mime_allowed(sniffed) {
                return Ok(sniffed.to_string());
            }
            return Err(format!("media type {sniffed} is not allowed"));
        }
        if let Some(ct) = response_ct {
            let norm = normalize_mime(ct);
            if !norm.is_empty()
                && norm != "application/octet-stream"
                && norm != "image/*"
                && self.mime_allowed(&norm)
            {
                return Ok(norm);
            }
        }
        if !declared.is_empty()
            && declared != "application/octet-stream"
            && declared != "image/*"
            && self.mime_allowed(declared)
        {
            return Ok(declared.to_string());
        }
        if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
            let guessed = mime_for_extension(ext);
            if guessed != "application/octet-stream" && self.mime_allowed(guessed) {
                return Ok(guessed.to_string());
            }
        }
        let label = if declared.is_empty() {
            "unknown"
        } else {
            declared
        };
        Err(format!("media type {label} is not allowed"))
    }

    fn fetch(&self, key: &str, index: usize, c: &Candidate) -> Result<AttachmentRef, String> {
        use std::net::ToSocketAddrs;
        let declared = normalize_mime(&c.mime);
        if !self.precheck_allowed(&declared, &c.name) {
            return Err(format!("media type {} is not allowed", c.mime));
        }
        if !url_allowed(&c.url, self.cfg.allow_loopback_http) {
            return Err("attachment url is not allowed".into());
        }
        let (host, port) =
            host_and_port(&c.url).ok_or_else(|| "attachment url has invalid host".to_string())?;
        let addrs: Vec<std::net::SocketAddr> = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|_| "attachment host resolution failed".to_string())?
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
                    .map_err(|e| format!("no bot token: {e}"))?;
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            match req.call() {
                Ok(r) => break r,
                Err(ureq::Error::Status(401, _)) if c.needs_bot_token && !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate();
                }
                Err(ureq::Error::Status(code, _)) => {
                    return Err(format!("download answered HTTP {code}"));
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(format!("download failed: {}", t.kind()));
                }
            }
        };
        let response_ct = resp.header("Content-Type").map(str::to_string);
        if resp
            .header("Content-Length")
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > self.cfg.max_bytes)
        {
            return Err(format!("larger than {} bytes", self.cfg.max_bytes));
        }
        let mut body = Vec::new();
        resp.into_reader()
            .take(self.cfg.max_bytes.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|e| format!("download failed: {}", e.kind()))?;
        let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
        if size > self.cfg.max_bytes {
            return Err(format!("larger than {} bytes", self.cfg.max_bytes));
        }
        let mime = self.resolve_mime(&declared, response_ct.as_deref(), &c.name, &body)?;
        let staged_name = ensure_extension(&c.name, &mime);
        let dir = self.cfg.dir.join(key);
        std::fs::create_dir_all(&dir).map_err(|e| format!("staging failed: {}", e.kind()))?;
        let path = dir.join(format!("{index}-{}", sanitize(&staged_name, 80)));
        std::fs::write(&path, &body).map_err(|e| format!("staging failed: {}", e.kind()))?;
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
    match extension_for_mime(mime) {
        Some(ext) => format!("{name}.{ext}"),
        None => name.to_string(),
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
