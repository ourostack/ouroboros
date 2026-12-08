//! Activity to Sense Protocol inbound conversion, including attachment staging.

use crate::activity::{
    Activity, host_and_port, is_forbidden_ip, origin_of, parse_rfc3339_ms, url_allowed,
};
use crate::card::choice_from_value;
use crate::hub::Hub;
use crate::token::TokenProvider;
use ouro_chat_sense::reaction::from_platform;
use ouro_sense_sdk::{AttachmentRef, ContentBlock, InboundParams};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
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
    format!("teams:{}:{}", act.conversation.id, activity_key(act))
}

/// Builds the inbound event for a verified activity, or `None` when it carries nothing the
/// agent should see (typing, conversation updates, empty messages).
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
    let conv = act.conversation.id.as_str();
    let mut thread_id = None;
    let blocks = match act.kind.as_str() {
        "message" => {
            thread_id = act.reply_to_id.clone().filter(|s| !s.is_empty());
            message_blocks(act, hub, &attachments, &attachment_errors)?
        }
        "messageReaction" => {
            let target = act.reply_to_id.clone().filter(|s| !s.is_empty())?;
            let blocks: Vec<ContentBlock> = act
                .reactions_added
                .iter()
                .map(|r| ContentBlock::Reaction {
                    target_external_id: target.clone(),
                    name: from_platform(&r.kind).map_or_else(|| r.kind.clone(), str::to_string),
                })
                .collect();
            if blocks.is_empty() {
                return None;
            }
            blocks
        }
        "invoke" => {
            let data = act.value.get("action").and_then(|a| a.get("data"))?;
            vec![approval_block(data)?]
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

fn approval_block(data: &Value) -> Option<ContentBlock> {
    let c = choice_from_value(data)?;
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
        return Some(vec![approval_block(&act.value)?]);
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
    /// Inline images live behind the connector and need the bot token; file downloads carry
    /// their own pre-authorized URL.
    pub needs_bot_token: bool,
}

pub fn candidates(act: &Activity) -> Vec<Candidate> {
    let service_origin = origin_of(&act.service_url);
    let mut out = Vec::new();
    for (i, a) in act.attachments.iter().enumerate() {
        let name = a.name.clone().unwrap_or_else(|| format!("attachment-{i}"));
        if a.content_type == FILE_DOWNLOAD_INFO {
            let Some(url) = a.content.get("downloadUrl").and_then(Value::as_str) else {
                continue;
            };
            let file_type = a
                .content
                .get("fileType")
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push(Candidate {
                url: url.into(),
                name,
                mime: mime_for_extension(file_type).into(),
                needs_bot_token: false,
            });
        } else if !a.content_type.starts_with("text/html")
            && !a.content_type.starts_with("application/vnd.microsoft.card")
            && let Some(url) = a.content_url.as_deref().filter(|u| !u.is_empty())
        {
            out.push(Candidate {
                url: url.into(),
                name,
                mime: a.content_type.clone(),
                needs_bot_token: service_origin.is_some() && origin_of(url) == service_origin,
            });
        }
    }
    out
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

    fn fetch(&self, key: &str, index: usize, c: &Candidate) -> Result<AttachmentRef, String> {
        use std::net::ToSocketAddrs;
        if !self.cfg.allowed_mimes.contains(&c.mime) {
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
        let mut req = agent.get(&c.url);
        if c.needs_bot_token {
            let token = self
                .tokens
                .token()
                .map_err(|e| format!("no bot token: {e}"))?;
            req = req.set("Authorization", &format!("Bearer {token}"));
        }
        let resp = req.call().map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("download answered HTTP {code}"),
            ureq::Error::Transport(t) => format!("download failed: {}", t.kind()),
        })?;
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
        let dir = self.cfg.dir.join(key);
        std::fs::create_dir_all(&dir).map_err(|e| format!("staging failed: {}", e.kind()))?;
        let path = dir.join(format!("{index}-{}", sanitize(&c.name, 80)));
        std::fs::write(&path, &body).map_err(|e| format!("staging failed: {}", e.kind()))?;
        Ok(AttachmentRef {
            handle: format!("attachment:teams:{key}-{index}"),
            mime: c.mime.clone(),
            bytes: size,
            name: Some(c.name.clone()),
            path: Some(path.to_string_lossy().into_owned()),
        })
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
