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
    pub channel_data: Option<ChannelData>,
}

impl Activity {
    /// Tenant of the conversation, from `channelData.tenant.id` or the conversation account.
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

    pub fn bot_mentioned(&self) -> bool {
        self.entities.iter().any(|e| {
            e.kind == "mention"
                && e.mentioned
                    .as_ref()
                    .is_some_and(|m| !m.id.is_empty() && m.id == self.recipient.id)
        })
    }

    /// Message text with the bot's own `<at>` mention removed and other mentions as `@Name`.
    pub fn clean_text(&self) -> String {
        let mut text = self.text.clone().unwrap_or_default();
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
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// True for `https` URLs, and for loopback `http` only when `allow_loopback_http` is set.
pub fn url_allowed(url: &str, allow_loopback_http: bool) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return host_of(url).is_some_and(|h| !h.is_empty());
    }
    if allow_loopback_http && lower.starts_with("http://") {
        return host_of(url).is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "[::1]");
    }
    false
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

/// Parses an RFC 3339 timestamp to Unix milliseconds.
pub fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let (date, rest) = s.split_once(['T', 't'])?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let split = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(split);
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    let offset_min = match zone.chars().next() {
        None | Some('Z' | 'z') => 0,
        Some(sign) => {
            let (h, m) = zone[1..].split_once(':')?;
            let total = h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?;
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
    let secs = days * 86_400 + hour * 3600 + (min - offset_min) * 60 + sec;
    u64::try_from(secs * 1000 + millis).ok()
}
