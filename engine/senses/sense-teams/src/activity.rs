//! Bot Framework activity wire types and the small parsing helpers around them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aad_object_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationAccount {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub conversation_type: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entity {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub mentioned: Option<Account>,
    #[serde(default)]
    pub text: Option<String>,
    /// On a `quotedReply` entity: `messageId`, and when Teams knows them `senderId`,
    /// `senderName` and `preview`. Kept loose so an odd field never costs the message.
    #[serde(default)]
    pub quoted_reply: Value,
}

/// The message a quoted reply quotes, as Teams describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quoted {
    pub message_id: String,
    pub sender_id: Option<String>,
    pub sender_name: Option<String>,
    /// What the quoted message said; absent when it was deleted.
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentIn {
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub content_url: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub content: Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageReaction {
    #[serde(default, rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Tenant {
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelData {
    #[serde(default)]
    pub tenant: Option<Tenant>,
    /// `{"id": ...}` of the channel a post is in; chats have none.
    #[serde(default)]
    pub channel: Value,
    /// `{"id": ...}` of the root message of the thread, on top-level messages and replies
    /// alike, where Teams threads the conversation.
    #[serde(default, rename = "replyChain")]
    pub reply_chain: Value,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub service_url: String,
    #[serde(default)]
    pub from: Account,
    #[serde(default)]
    pub recipient: Account,
    #[serde(default)]
    pub conversation: ConversationAccount,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub reply_to_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub attachments: Vec<AttachmentIn>,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub reactions_added: Vec<MessageReaction>,
    #[serde(default)]
    pub reactions_removed: Vec<MessageReaction>,
    #[serde(default)]
    pub channel_data: Option<ChannelData>,
}

impl Activity {
    /// Tenant of the conversation, not of the sender (a chat can hold people from other
    /// organisations), from `channelData.tenant.id` or the conversation account.
    pub fn tenant_id(&self) -> Option<&str> {
        self.channel_data
            .as_ref()
            .and_then(|c| c.tenant.as_ref())
            .and_then(|t| t.id.as_deref())
            .or(self.conversation.tenant_id.as_deref())
    }

    /// AAD object id when Teams supplies it, else the channel-scoped user id.
    pub fn sender_id(&self) -> &str {
        self.from
            .aad_object_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.from.id)
    }

    /// Whether this happened in a channel rather than a chat. One-on-one and group chats are
    /// both chats, and card actions in a one-on-one chat can arrive marked `groupChat`, so a
    /// chat is anything that is not a channel.
    pub fn is_channel(&self) -> bool {
        self.conversation.conversation_type.as_deref() == Some("channel")
            || self
                .channel_data
                .as_ref()
                .and_then(|c| id_of(&c.channel))
                .is_some()
    }

    /// The root message of the thread this activity belongs to (`channelData.replyChain.id`),
    /// where Teams says.
    pub fn reply_chain_id(&self) -> Option<String> {
        self.channel_data
            .as_ref()
            .and_then(|c| id_of(&c.reply_chain))
    }

    /// The first message this one quotes, from its `quotedReply` entity.
    pub fn quoted(&self) -> Option<Quoted> {
        self.entities
            .iter()
            .filter(|e| e.kind.eq_ignore_ascii_case("quotedReply"))
            .find_map(|e| {
                let q = &e.quoted_reply;
                let field = |key: &str| q.get(key).and_then(text_of);
                let deleted = q.get("isReplyDeleted").and_then(Value::as_bool) == Some(true);
                Some(Quoted {
                    message_id: field("messageId")?,
                    sender_id: field("senderId"),
                    sender_name: field("senderName"),
                    preview: field("preview").filter(|_| !deleted),
                })
            })
    }

    pub fn bot_mentioned(&self) -> bool {
        self.entities.iter().any(|e| {
            e.kind == "mention"
                && e.mentioned
                    .as_ref()
                    .is_some_and(|m| !m.id.is_empty() && m.id == self.recipient.id)
        })
    }

    /// The html copies of the message Teams attaches beside its text.
    pub fn html(&self) -> impl Iterator<Item = &str> {
        self.attachments
            .iter()
            .filter(|a| {
                a.content_type
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/html")
            })
            .filter_map(|a| a.content.as_str())
    }

    /// Message text with the bot's own `<at>` mention removed, other mentions as `@Name`, and
    /// the smileys Teams leaves out of it.
    pub fn clean_text(&self) -> String {
        let text = self.text.as_deref().unwrap_or_default();
        let html = self.html().next().unwrap_or_default();
        self.clean(crate::smiley::put_back(text, html))
    }

    /// [`Self::clean_text`] without the smileys.
    pub fn typed_text(&self) -> String {
        self.clean(self.text.clone().unwrap_or_default())
    }

    fn clean(&self, mut text: String) -> String {
        for e in self.entities.iter().filter(|e| e.kind == "mention") {
            let Some(tag) = e.text.as_deref().filter(|t| !t.is_empty()) else {
                continue;
            };
            let is_bot = e
                .mentioned
                .as_ref()
                .is_some_and(|m| !m.id.is_empty() && m.id == self.recipient.id);
            if is_bot {
                text = text.replace(tag, "");
            } else if let Some(name) = e.mentioned.as_ref().and_then(|m| m.name.as_deref()) {
                text = text.replace(tag, &format!("@{name}"));
            }
        }
        let stripped: String = strip_quote_placeholders(&text)
            .chars()
            .filter(|c| !matches!(c, '\u{200b}' | '\u{200c}' | '\u{feff}'))
            .collect();
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// A string or number field as trimmed, non-empty text.
fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The `id` of a `{"id": ...}` reference.
fn id_of(v: &Value) -> Option<String> {
    v.get("id").and_then(text_of)
}

/// Removes the `<quoted messageId="..."/>` placeholders Teams puts in a quoted reply's text;
/// the quote itself travels as `transport_meta.reply_to`.
fn strip_quote_placeholders(text: &str) -> String {
    const OPEN: &str = "<quoted";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let is_tag = after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>');
        match after.find('>').filter(|_| is_tag) {
            Some(end) => {
                out.push_str(&rest[..start]);
                out.push(' ');
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[..start + OPEN.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// True for HTTPS URLs hosted on Microsoft's Bot Framework / Teams media domains where the bot's
/// bearer token may safely be sent to fetch inline images.
pub fn is_trusted_teams_media_host(url: &str) -> bool {
    if !url.to_ascii_lowercase().starts_with("https://") {
        return false;
    }
    let Some(host) = host_of(url) else {
        return false;
    };
    let bare = host.trim_matches(['[', ']']);
    const SUFFIXES: [&str; 4] = [
        "botframework.com",
        "trafficmanager.net",
        "teams.microsoft.com",
        "skype.com",
    ];
    SUFFIXES.iter().any(|suffix| {
        bare == *suffix
            || (bare.len() > suffix.len()
                && bare.ends_with(suffix)
                && bare.as_bytes()[bare.len() - suffix.len() - 1] == b'.')
    })
}

/// True for non-private `https` URLs, and for loopback `http`/`https` ONLY when
/// `allow_loopback_http` is set (tests). Blocks loopback, RFC1918 private, link-local
/// (including cloud metadata `169.254.169.254`), CGNAT, internal hostnames, and IPv4-mapped IPv6.
pub fn url_allowed(url: &str, allow_loopback_http: bool) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(host) = host_of(url).filter(|h| !h.is_empty()) else {
        return false;
    };
    let bare = host.trim_matches(['[', ']']);
    let is_loopback_name = bare == "localhost"
        || bare.ends_with(".localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if lower.starts_with("http://") {
        return allow_loopback_http && is_loopback_name;
    }
    if !lower.starts_with("https://") {
        return false;
    }
    if !allow_loopback_http {
        if is_loopback_name || bare == "metadata.google.internal" || bare.ends_with(".internal") {
            return false;
        }
        if let Ok(ip) = bare.parse::<std::net::IpAddr>()
            && is_forbidden_ip(ip)
        {
            return false;
        }
    }
    true
}

pub fn is_forbidden_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || o[0] == 0
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(std::net::IpAddr::V4(v4));
            }
            let segs = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] & 0xffc0) == 0xfec0
                || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        }
    }
}

/// Extracts `(host, port)` from an `http(s)` URL for DNS resolution and SSRF validation.
pub fn host_and_port(url: &str) -> Option<(String, u16)> {
    let origin = origin_of(url)?;
    let (scheme, authority) = origin.split_once("://")?;
    if authority.contains('@') {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    if let Some(inner) = authority.strip_prefix('[') {
        let (h, rest) = inner.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if rest.is_empty() => default_port,
            None => return None,
        };
        return Some((h.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((authority.to_string(), default_port)),
    }
}

/// `scheme://host[:port]` of a URL, lowercased, used to decide whether to attach credentials.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    ))
}

fn host_of(url: &str) -> Option<String> {
    let origin = origin_of(url)?;
    let authority = origin.split_once("://")?.1;
    if authority.contains('@') {
        return None;
    }
    if authority.starts_with('[') {
        return authority.split_once(']').map(|(h, _)| format!("{h}]"));
    }
    Some(authority.split(':').next()?.to_string())
}

/// Percent-encodes a URL path segment (conversation ids carry `:`, `;` and `@`).
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parses an RFC 3339 timestamp to Unix milliseconds with strict bounds and checked arithmetic.
pub fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let (date, rest) = s.split_once(['T', 't'])?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    let split = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(split);
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    let offset_min = match zone.chars().next() {
        None | Some('Z' | 'z') => 0i64,
        Some(sign) => {
            let (h, m) = zone[1..].split_once(':')?;
            let oh = h.parse::<i64>().ok()?;
            let om = m.parse::<i64>().ok()?;
            if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                return None;
            }
            let total = oh.checked_mul(60)?.checked_add(om)?;
            if sign == '-' { -total } else { total }
        }
    };
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600)?
        .checked_add((min - offset_min) * 60)?
        .checked_add(sec)?;
    let total_ms = secs.checked_mul(1000)?.checked_add(millis)?;
    u64::try_from(total_ms).ok()
}
