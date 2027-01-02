//! SSRF-hardened `fetch_url` tool for reading web pages, seeing pictures and watching YouTube videos
//! (metadata + full timestamped transcript).
//!
//! Security properties:
//! - Requires `Trust::Friend` or `Trust::Family` (refuses `Stranger` and `Acquaintance`).
//! - Permits only `http://` and `https://` URLs with no embedded userinfo.
//! - Opens an address on the agent's own network only when a `Trust::Family` call names its host: no
//!   page can redirect to another one.
//! - Otherwise resolves DNS upfront, refuses any loopback, RFC1918 private, link-local/cloud-metadata,
//!   CGNAT, ULA, unspecified, multicast, broadcast, documentation, benchmarking, IPv4-mapped
//!   IPv6, or NAT64 address, and pins the validated `SocketAddr` list via `ureq::Resolver` on
//!   every hop to eliminate DNS-rebinding TOCTOU.
//! - Manually follows up to 5 HTTP 3xx redirects, re-validating every `Location` hop.
//! - Enforces a 2 MiB download cap and 20s deadline.

use crate::vision::{MAX_IMAGE_BYTES, detect_image_mime, encode_base64};
use crate::{amazon, github};
use ouro_core::outside::Words;
use ouro_core::{
    ContentBlock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust, given,
};
use serde_json::{Value, json};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use url::{Host, Url};

pub const DEFAULT_MAX_CHARS: usize = 24_000;
pub const MAX_CHARS_CAP: usize = 60_000;
pub const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_REDIRECTS: usize = 5;
/// Pictures one page brings with it; the rest are a comment's own link away.
// 10: this change's agent 2026-12-30, more than most comments have and few enough to take in; guess
const MAX_PICTURES: usize = 10;

pub(crate) const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// The User-Agent that says which agent is asking. `Agent/<name>` is the form Amazon's
/// Conditions of Use require of every agent.
pub(crate) fn agent_user_agent(name: &str) -> String {
    let name: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("ouro-agent/2.0 (https://github.com/ourostack/ouroboros) Agent/{name}")
}

const YOUTUBE_ANDROID_USER_AGENT: &str =
    "com.google.android.youtube/20.10.38 (Linux; U; Android 14)";
const YOUTUBE_ANDROID_VERSION: &str = "20.10.38";
const DEFAULT_YOUTUBE_ORIGIN: &str = "https://www.youtube.com";

pub struct WebTools {
    max_bytes: usize,
    timeout: Duration,
    max_redirects: usize,
    user_agent: String,
    github: Box<github::Get>,
    #[cfg(test)]
    allow_loopback: bool,
    #[cfg(test)]
    youtube_origin_override: Option<String>,
}

impl Default for WebTools {
    fn default() -> Self {
        Self::new()
    }
}

impl WebTools {
    pub fn new() -> Self {
        Self {
            max_bytes: MAX_DOWNLOAD_BYTES,
            timeout: DEFAULT_TIMEOUT,
            max_redirects: MAX_REDIRECTS,
            user_agent: agent_user_agent("ouro"),
            github: Box::new(github::gh),
            #[cfg(test)]
            allow_loopback: false,
            #[cfg(test)]
            youtube_origin_override: None,
        }
    }

    /// Names the agent in the User-Agent of every page it fetches.
    pub fn with_agent_name(mut self, name: &str) -> Self {
        self.user_agent = agent_user_agent(name);
        self
    }

    fn allow_loopback(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_loopback
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn youtube_origin(&self) -> &str {
        #[cfg(test)]
        if let Some(origin) = self.youtube_origin_override.as_deref() {
            return origin;
        }
        DEFAULT_YOUTUBE_ORIGIN
    }

    fn fetch_url(
        &self,
        input: &Value,
        trust: Trust,
    ) -> Result<(String, Vec<ContentBlock>), String> {
        let raw_url = input
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`url` (non-empty string) is required".to_string())?;
        let offset = match input.get("offset") {
            None | Some(Value::Null) => 0usize,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| "`offset` must be a non-negative integer".to_string())?
                .try_into()
                .unwrap_or(usize::MAX),
        };
        let max_chars = match given(input, "max_chars") {
            None => DEFAULT_MAX_CHARS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`max_chars` must be a positive integer".to_string())?;
                usize::try_from(raw)
                    .unwrap_or(MAX_CHARS_CAP)
                    .min(MAX_CHARS_CAP)
            }
        };

        let parsed = parse_and_check_url_syntax(raw_url)?;
        let mut deadline = Instant::now() + self.timeout;

        if let Some(video_id) = extract_youtube_video_id(&parsed) {
            let content = self.fetch_youtube(&video_id, deadline)?;
            return Ok((paginate_chars(&content, offset, max_chars, &[]), vec![]));
        }

        let mut unread = None;
        if let Some(ask) = through_gh(trust, &parsed) {
            match github::read(&ask, &*self.github, self.timeout) {
                Ok((text, pictures)) => {
                    return Ok(self.with_pictures(&text, &pictures, offset, max_chars));
                }
                Err(why) => {
                    unread = Some(why);
                    deadline = Instant::now() + self.timeout;
                }
            }
        }

        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            (
                "Accept",
                "text/html,text/plain,application/json;q=0.9,*/*;q=0.5",
            ),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Accept-Encoding", "identity"),
        ];
        // Family can open a private address from the shell already.
        let family = trust == Trust::Family;
        let body = self
            .http_get(parsed.as_str(), &headers, deadline, family)
            .map_err(|e| match &unread {
                Some(why) => format!("{e}. `gh` couldn't read it either: {why}"),
                None => e,
            })?;
        let at_home = body.private.map(|ip| {
            let host = parsed.host_str().unwrap_or_default();
            format!("[`{host}` is at {ip}, not a public address]")
        });
        let with_note = |said: String| match &at_home {
            Some(note) => format!("{said}\n{note}"),
            None => said,
        };
        if body.status == 204 {
            return Ok((with_note("(no content: HTTP 204)".into()), vec![]));
        }
        let mime = body
            .content_type
            .split(';')
            .next()
            .unwrap_or("text/plain")
            .trim()
            .to_ascii_lowercase();
        let is_html = mime == "text/html" || mime == "application/xhtml+xml";
        let is_text = is_html
            || mime.starts_with("text/")
            || mime == "application/json"
            || mime.ends_with("+json")
            || mime == "application/xml"
            || mime.ends_with("+xml");
        if let Some(mime) = detect_image_mime(&body.bytes) {
            let picture = picture(&body, mime, parsed.path())?;
            let said = format!("[picture, {mime}, {} bytes: shown here]", body.bytes.len());
            return Ok((with_note(said), vec![picture]));
        }
        if !is_text {
            let said = format!("[content type `{mime}`; binary content not shown]");
            return Ok((with_note(said), vec![]));
        }
        let decoded = String::from_utf8_lossy(&body.bytes);
        if is_html && amazon::is_captcha(&decoded) {
            return Err(format!("{}: {parsed}", amazon::CAPTCHA_REFUSAL));
        }
        let text = if let Some(product) = is_html.then(|| amazon::product_text(&decoded)).flatten()
        {
            product
        } else if is_html {
            html_to_text(&decoded)
        } else {
            decoded.into_owned()
        };
        let mut notes = Vec::new();
        if body.truncated {
            notes.push(format!("[download truncated at {} bytes]", self.max_bytes));
        }
        notes.extend(at_home);
        // What a signed-out reader gets can be a sign-in page, which says nothing of why.
        notes
            .extend(unread.map(|why| format!("[as anyone sees it; `gh` couldn't read it: {why}]")));
        Ok((paginate_chars(&text, offset, max_chars, &notes), vec![]))
    }

    /// The part of `text` asked for, and the pictures it marks as `[picture N...]`.
    fn with_pictures(
        &self,
        text: &str,
        pictures: &[String],
        offset: usize,
        max_chars: usize,
    ) -> (String, Vec<ContentBlock>) {
        let page = paginate_chars(text, offset, max_chars, &[]);
        // Each comes with the page its mark starts on, though the mark may end on the next.
        let starts_here = |n: &usize| {
            let mark = format!("[picture {n}");
            let mut found = text.match_indices(&mark).filter(|(at, _)| {
                let after = &text[at + mark.len()..];
                after.starts_with(']') || after.starts_with(':')
            });
            found.next().is_some_and(|(at, _)| {
                let at = text[..at].chars().count();
                at >= offset && at - offset < max_chars
            })
        };
        let here: Vec<usize> = (1..=pictures.len()).filter(starts_here).collect();
        let (mut shown, mut notes) = (Vec::new(), Vec::new());
        let deadline = Instant::now() + self.timeout;
        let headers = [("User-Agent", self.user_agent.as_str())];
        for n in here.iter().take(MAX_PICTURES) {
            let opened = self.http_get(&pictures[n - 1], &headers, deadline, false);
            let seen = opened.map_err(|why| why_unopened(&why)).and_then(|body| {
                let mime = detect_image_mime(&body.bytes).ok_or("it isn't a picture I can see")?;
                picture(&body, mime, &format!("picture {n}"))
            });
            match seen {
                Ok(picture) => shown.push(picture),
                Err(why) => notes.push(format!("[picture {n} couldn't be opened: {why}]")),
            }
        }
        if here.len() > MAX_PICTURES {
            notes.push(format!(
                "[the first {MAX_PICTURES} of {} pictures are shown; fetch a comment's own link to see its pictures]",
                here.len()
            ));
        }
        if notes.is_empty() {
            return (page, shown);
        }
        (format!("{page}\n{}", notes.join("\n")), shown)
    }

    fn http_get(
        &self,
        start_url: &str,
        headers: &[(&str, &str)],
        deadline: Instant,
        family: bool,
    ) -> Result<HttpBody, String> {
        let mut current = start_url.to_string();
        // The host the call named, when it has a private address, and where it was then.
        let mut home: Option<(String, IpAddr, Vec<SocketAddr>)> = None;
        for hop in 0..=self.max_redirects {
            let remaining = remaining_timeout(deadline)?;
            let parsed = parse_and_check_url_syntax(&current)?;
            let host = parsed.host_str().unwrap_or_default().to_string();
            let (private, pinned_addrs) = if let Some((named, ip, addrs)) = &home
                && *named == host
            {
                let port = parsed.port_or_known_default().unwrap_or_default();
                let addrs = addrs.iter().map(|a| SocketAddr::new(a.ip(), port));
                (Some(*ip), addrs.collect())
            } else if family && hop == 0 {
                let addrs = resolve(&parsed)?;
                let ip = private_ip(&addrs, self.allow_loopback());
                home = ip.map(|ip| (host, ip, addrs.clone()));
                (ip, addrs)
            } else {
                let found = validate_and_resolve(&current, self.allow_loopback());
                let (_, addrs) = found.map_err(|e| match hop {
                    // Not a public address, which `family` would have opened above.
                    0 if e.starts_with("refused: ") => {
                        format!("{e}; opening it needs Family trust")
                    }
                    0 => e,
                    _ => format!("the page redirects to {current}: {e}"),
                })?;
                (None, addrs)
            };
            let agent = ureq::AgentBuilder::new()
                .resolver(PinnedResolver {
                    addrs: pinned_addrs,
                })
                .timeout_connect(remaining)
                .timeout_read(remaining)
                .timeout(remaining)
                .redirects(0)
                .build();
            let mut req = agent.get(parsed.as_str());
            for (k, v) in headers {
                req = req.set(k, v);
            }
            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(code, _)) => {
                    return Err(format!("HTTP {code} fetching {parsed}"));
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(format!("request failed for {parsed}: {t}"));
                }
            };
            let status = resp.status();
            if (300..400).contains(&status) {
                let Some(location) = resp.header("location") else {
                    return Err(format!("HTTP {status} redirect without Location header"));
                };
                if hop >= self.max_redirects {
                    return Err(format!(
                        "too many redirects (exceeded limit of {})",
                        self.max_redirects
                    ));
                }
                let next = parsed
                    .join(location.trim())
                    .map_err(|e| format!("invalid redirect Location `{location}`: {e}"))?;
                current = next.into();
                continue;
            }
            // A picture may be bigger than a page, whatever the server calls it.
            let most = usize::try_from(MAX_IMAGE_BYTES).unwrap_or(usize::MAX);
            let mut body = read_response_body(resp, parsed, most.max(self.max_bytes))?;
            if body.bytes.len() > self.max_bytes && detect_image_mime(&body.bytes).is_none() {
                body.bytes.truncate(self.max_bytes);
                body.truncated = true;
            }
            return Ok(HttpBody { private, ..body });
        }
        Err(format!(
            "too many redirects (exceeded limit of {})",
            self.max_redirects
        ))
    }

    fn http_post_json(
        &self,
        raw_url: &str,
        headers: &[(&str, &str)],
        payload: &Value,
        deadline: Instant,
    ) -> Result<HttpBody, String> {
        let remaining = remaining_timeout(deadline)?;
        let (parsed, pinned_addrs) = validate_and_resolve(raw_url, self.allow_loopback())?;
        let agent = ureq::AgentBuilder::new()
            .resolver(PinnedResolver {
                addrs: pinned_addrs,
            })
            .timeout_connect(remaining)
            .timeout_read(remaining)
            .timeout(remaining)
            .redirects(0)
            .build();
        let mut req = agent
            .post(parsed.as_str())
            .set("Content-Type", "application/json")
            .set("Accept-Encoding", "identity");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let body_text = payload.to_string();
        let resp = match req.send_string(&body_text) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("HTTP {code} posting to {parsed}"));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(format!("POST request failed for {parsed}: {t}"));
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {} posting to {parsed}", resp.status()));
        }
        read_response_body(resp, parsed, self.max_bytes)
    }

    fn fetch_youtube(&self, video_id: &str, deadline: Instant) -> Result<String, String> {
        let origin = self.youtube_origin().trim_end_matches('/');
        let watch_url = format!("{origin}/watch?v={video_id}");
        let watch_headers = [
            ("User-Agent", BROWSER_USER_AGENT),
            ("Accept-Language", "en-US,en;q=0.9"),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
            ("Accept-Encoding", "identity"),
        ];

        let mut meta = YouTubeMetadata::default();
        let mut watch_tracks = Vec::new();
        let mut api_key: Option<String> = None;

        if let Ok(watch_resp) = self.http_get(&watch_url, &watch_headers, deadline, false) {
            let html = String::from_utf8_lossy(&watch_resp.bytes);
            api_key = extract_innertube_api_key(&html);
            if let Some(player) = extract_yt_initial_player_response(&html) {
                meta.merge_from_player_response(&player);
                watch_tracks = extract_caption_tracks(&player);
            }
        }

        let mut innertube_tracks = Vec::new();
        if let Some(key) = api_key.as_deref() {
            let player_url = format!("{origin}/youtubei/v1/player?key={key}");
            let payload = json!({
                "context": {
                    "client": {
                        "clientName": "ANDROID",
                        "clientVersion": YOUTUBE_ANDROID_VERSION,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "videoId": video_id
            });
            let android_headers = [
                ("User-Agent", YOUTUBE_ANDROID_USER_AGENT),
                ("Accept-Language", "en-US,en;q=0.9"),
            ];
            if let Ok(resp) = self.http_post_json(&player_url, &android_headers, &payload, deadline)
                && let Ok(player) = serde_json::from_slice::<Value>(&resp.bytes)
            {
                meta.merge_from_player_response(&player);
                innertube_tracks = extract_caption_tracks(&player);
            }
        }

        // oEmbed fallback if title or channel is still missing.
        if meta.title.is_none() || meta.author.is_none() {
            let oembed_url = format!(
                "{origin}/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{video_id}&format=json"
            );
            if let Ok(resp) = self.http_get(&oembed_url, &watch_headers, deadline, false)
                && let Ok(val) = serde_json::from_slice::<Value>(&resp.bytes)
            {
                if meta.title.is_none() {
                    meta.title = val
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if meta.author.is_none() {
                    meta.author = val
                        .get("author_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
        }

        let candidate_lists: [&[CaptionTrack]; 2] = [&innertube_tracks, &watch_tracks];
        let mut transcript_segments: Vec<(u64, String)> = Vec::new();
        let mut chosen_track: Option<CaptionTrack> = None;

        for tracks in candidate_lists {
            if let Some(track) = select_caption_track(tracks) {
                let cap_url = track.base_url.replace("&amp;", "&");
                let cap_headers = [
                    ("User-Agent", YOUTUBE_ANDROID_USER_AGENT),
                    ("Accept-Language", "en-US,en;q=0.9"),
                    ("Accept-Encoding", "identity"),
                ];
                if let Ok(cap_resp) = self.http_get(&cap_url, &cap_headers, deadline, false) {
                    let xml = String::from_utf8_lossy(&cap_resp.bytes);
                    let parsed_segments = parse_youtube_caption_xml(&xml);
                    if !parsed_segments.is_empty() {
                        transcript_segments = parsed_segments;
                        chosen_track = Some(track.clone());
                        break;
                    }
                }
            }
        }

        if meta.title.is_none()
            && meta.author.is_none()
            && meta.description.is_none()
            && transcript_segments.is_empty()
        {
            return Err(format!(
                "could not retrieve metadata or captions for YouTube video `{video_id}`"
            ));
        }

        let mut out = String::new();
        out.push_str(&format!(
            "Title: {}\n",
            meta.title.as_deref().unwrap_or("(untitled)")
        ));
        if let Some(author) = meta.author.as_deref() {
            out.push_str(&format!("Channel: {author}\n"));
        }
        if let Some(secs) = meta.length_seconds {
            out.push_str(&format!("Duration: {}\n", format_timestamp(secs)));
        }
        out.push_str(&format!(
            "URL: https://www.youtube.com/watch?v={video_id}\n"
        ));
        if let Some(desc) = meta.description.as_deref() {
            out.push_str("\nDescription:\n");
            out.push_str(desc);
            out.push('\n');
        }
        if let Some(track) = chosen_track {
            let kind_label = if track
                .kind
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case("asr"))
            {
                "auto-generated"
            } else {
                "manual"
            };
            out.push_str(&format!(
                "\nTranscript ({}, {kind_label}):\n",
                track.language_code
            ));
            for (secs, text) in &transcript_segments {
                out.push_str(&format!("[{}] {text}\n", format_timestamp(*secs)));
            }
        } else {
            out.push_str("\nTranscript: (no captions available for this video)\n");
        }
        Ok(out.trim_end().to_string())
    }
}

impl ToolExecutor for WebTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "fetch_url",
                "Fetch a web page as readable text, a picture so you can see it, an Amazon product's prices, stock, delivery and details, or a YouTube video's metadata and timestamped transcript. In a Family turn a GitHub issue, pull request or comment link opens with its pictures, private repositories included. offset and max_chars (default 24000, at most 60000) page through it. A private or loopback address needs Family trust; downloads stop at 2 MiB and 20 s.",
                json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "http:// or https:// URL to fetch (web page, picture, GitHub issue or YouTube video URL)."
                        },
                        "offset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Character offset for paginating long articles or transcripts (default 0)."
                        },
                        "max_chars": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_CHARS_CAP,
                            "description": "Maximum characters to return (default 24000, capped at 60000)."
                        }
                    }
                }),
            )
            .for_web_lookup()
            .needing_for("a private address", Trust::Family)
            .in_chat()
            .with_outside("a web page"),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "fetch_url" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        if ctx.trust < Trust::Friend {
            return ToolOutcome::error(format!(
                "`fetch_url` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        match self.fetch_url(&call.input, ctx.trust) {
            Ok((text, pictures)) => {
                let url = call.input["url"].as_str().unwrap_or_default().trim();
                ToolOutcome::ok_with_media(text, pictures)
                    .with_words(Words::From(format!("web page {url}")))
            }
            Err(err) => ToolOutcome::error(err),
        }
    }
}

/// What to ask `gh` for in place of the page at `url`. It opens what its owner can, so only family
/// may.
fn through_gh(trust: Trust, url: &Url) -> Option<github::Ask> {
    (trust == Trust::Family).then(|| github::asks(url))?
}

/// `why` a picture's address didn't open, without the address: whoever has it can open the picture.
fn why_unopened(why: &str) -> String {
    let status = why.strip_prefix("HTTP ").and_then(|w| w.split(' ').next());
    match status {
        Some(status) => format!("HTTP {status}"),
        None if why.contains("refused") => "it leads to an address that isn't public".into(),
        None if why.contains("timed out") => "it took too long".into(),
        None => "the request failed".into(),
    }
}

/// `body` as a picture the model sees.
fn picture(body: &HttpBody, mime: &str, name: &str) -> Result<ContentBlock, String> {
    if body.truncated {
        return Err(format!(
            "the picture is over {} MiB, too big to show",
            body.bytes.len() / (1024 * 1024)
        ));
    }
    Ok(ContentBlock::media(
        format!("data:{mime};base64,{}", encode_base64(&body.bytes)),
        mime,
        Some(name.to_string()),
    ))
}

pub(crate) struct HttpBody {
    pub(crate) status: u16,
    pub(crate) content_type: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
    /// The address it came from, when that is a private one the call named.
    pub(crate) private: Option<IpAddr>,
}

pub(crate) fn read_response_body(
    resp: ureq::Response,
    parsed: Url,
    max_bytes: usize,
) -> Result<HttpBody, String> {
    let status = resp.status();
    let content_type = resp
        .header("content-type")
        .unwrap_or("text/plain")
        .to_string();
    if status == 204 {
        return Ok(HttpBody {
            status,
            content_type,
            bytes: Vec::new(),
            truncated: false,
            private: None,
        });
    }
    let mut bytes = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    resp.into_reader()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed reading response from {parsed}: {e}"))?;
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    Ok(HttpBody {
        status,
        content_type,
        bytes,
        truncated,
        private: None,
    })
}

pub(crate) fn remaining_timeout(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "request timed out".to_string())
}

pub(crate) struct PinnedResolver {
    pub(crate) addrs: Vec<SocketAddr>,
}

impl ureq::Resolver for PinnedResolver {
    fn resolve(&self, _netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        Ok(self.addrs.clone())
    }
}

/// Returns `true` for any IP address that is not globally routable on the public internet:
/// loopback, RFC1918 private, link-local / cloud metadata, CGNAT, ULA, unspecified, broadcast,
/// multicast, documentation, benchmarking, reserved, IPv4-mapped IPv6, and NAT64 prefixes.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => is_forbidden_v6(v6),
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // "This network" 0.0.0.0/8
        || o[0] == 0
        // Shared / CGNAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        // IETF protocol assignments 192.0.0.0/24
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // Benchmarking 198.18.0.0/15
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // Reserved 240.0.0.0/4
        || o[0] >= 240
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique-local fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Site-local (deprecated) fec0::/10
        || (segs[0] & 0xffc0) == 0xfec0
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        // Benchmarking 2001:2::/48
        || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0)
        // Discard-only 100::/64
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
        // NAT64 well-known 64:ff9b::/96 and local-use 64:ff9b:1::/48
        || (segs[0] == 0x0064
            && segs[1] == 0xff9b
            && ((segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0)
                || segs[2] == 0x0001))
        // Deprecated IPv4-compatible ::/96
        || (segs[0] == 0
            && segs[1] == 0
            && segs[2] == 0
            && segs[3] == 0
            && segs[4] == 0
            && segs[5] == 0)
        // IPv4-translated ::ffff:0:0/96
        || (segs[0] == 0
            && segs[1] == 0
            && segs[2] == 0
            && segs[3] == 0
            && segs[4] == 0xffff
            && segs[5] == 0)
}

fn ip_allowed(ip: IpAddr, allow_loopback: bool) -> bool {
    if allow_loopback && ip.is_loopback() {
        return true;
    }
    !is_forbidden_ip(ip)
}

pub(crate) fn parse_and_check_url_syntax(raw_url: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw_url.trim()).map_err(|e| format!("invalid URL `{raw_url}`: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "refused: only http and https URLs are permitted, not `{other}`"
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("refused: embedded URL credentials (userinfo) are forbidden".into());
    }
    if parsed.host().is_none() {
        return Err("invalid URL: missing host".into());
    }
    Ok(parsed)
}

/// Where `parsed` leads, whatever network that is on.
fn resolve(parsed: &Url) -> Result<Vec<SocketAddr>, String> {
    let host = parsed.host_str().unwrap_or_default();
    let addrs = parsed
        .socket_addrs(|| None)
        .map_err(|e| format!("DNS resolution failed for `{host}`: {e}"))?;
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for `{host}`"));
    }
    Ok(addrs)
}

/// The first of `addrs` that is not on the public internet.
fn private_ip(addrs: &[SocketAddr], allow_loopback: bool) -> Option<IpAddr> {
    let mut ips = addrs.iter().map(SocketAddr::ip);
    ips.find(|ip| !ip_allowed(*ip, allow_loopback))
}

pub(crate) fn validate_and_resolve(
    raw_url: &str,
    allow_loopback: bool,
) -> Result<(Url, Vec<SocketAddr>), String> {
    let parsed = parse_and_check_url_syntax(raw_url)?;
    if let Some(Host::Domain(domain)) = parsed.host() {
        let lower = domain.trim_end_matches('.').to_ascii_lowercase();
        if !allow_loopback
            && (lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".internal")
                || lower.ends_with(".local"))
        {
            return Err(format!("refused: `{domain}` is a local or internal host"));
        }
    }
    let addrs = resolve(&parsed)?;
    if let Some(ip) = private_ip(&addrs, allow_loopback) {
        return Err(format!(
            "refused: `{}` is at {ip}, a private, local, or non-routable address",
            parsed.host_str().unwrap_or_default()
        ));
    }
    Ok((parsed, addrs))
}

// ---- Pagination -------------------------------------------------------------------------------

fn paginate_chars(text: &str, offset: usize, max_chars: usize, extra_notes: &[String]) -> String {
    let total_chars = text.chars().count();
    if offset > 0 && offset >= total_chars {
        return format!("[offset {offset} is past end of content ({total_chars} characters)]");
    }
    let page: String = text.chars().skip(offset).take(max_chars).collect();
    let end = offset + page.chars().count();
    let mut notes = Vec::new();
    if end < total_chars {
        notes.push(format!(
            "[characters {offset}-{end} of {total_chars}; pass offset={end} to read more]"
        ));
    }
    notes.extend(extra_notes.iter().cloned());
    if notes.is_empty() {
        page
    } else if page.is_empty() {
        notes.join("\n")
    } else {
        format!("{page}\n{}", notes.join("\n"))
    }
}

// ---- HTML to readable text --------------------------------------------------------------------

/// Converts HTML into readable plain text: preserves `<title>` as a header, removes comments and
/// `<script>`/`<style>`/`<nav>`/`<noscript>`/`<head>`, turns block tags into newlines, strips
/// remaining tags, and decodes common/numeric HTML entities.
pub fn html_to_text(html: &str) -> String {
    let title = extract_tag_inner(html, "title").map(|t| {
        decode_html_entities(&strip_all_tags(&t))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    });

    let mut work = strip_html_comments(html);
    for tag in ["script", "style", "noscript", "head", "nav", "title"] {
        work = strip_tag_blocks(&work, tag);
    }
    let with_breaks = convert_tags_to_text(&work);
    let decoded = decode_html_entities(&with_breaks);

    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    for raw_line in decoded.lines() {
        let collapsed: String = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(collapsed);
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let body = lines.join("\n");

    match title.filter(|t| !t.is_empty()) {
        Some(t) if body.is_empty() => t,
        Some(t) => format!("{t}\n\n{body}"),
        None => body,
    }
}

pub(crate) fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn find_tag_start(haystack: &str, needle_lower: &str, closing: bool) -> Option<(usize, usize)> {
    let bytes = haystack.as_bytes();
    let prefix_len = if closing { 2 } else { 1 };
    let nlen = needle_lower.len();
    let mut i = 0;
    while i + prefix_len + nlen < bytes.len() + 1 {
        if bytes[i] == b'<'
            && (!closing || bytes.get(i + 1) == Some(&b'/'))
            && haystack
                .get(i + prefix_len..i + prefix_len + nlen)
                .is_some_and(|s| s.eq_ignore_ascii_case(needle_lower))
        {
            let after_name = i + prefix_len + nlen;
            let boundary_ok = match bytes.get(after_name) {
                Some(&b) => b.is_ascii_whitespace() || b == b'>' || b == b'/',
                None => false,
            };
            if boundary_ok && let Some(rel_end) = haystack[after_name..].find('>') {
                return Some((i, after_name + rel_end + 1));
            }
        }
        i += 1;
    }
    None
}

fn extract_tag_inner(html: &str, tag: &str) -> Option<String> {
    let (_, open_end) = find_tag_start(html, tag, false)?;
    let (close_start, _) = find_tag_start(&html[open_end..], tag, true)?;
    Some(html[open_end..open_end + close_start].to_string())
}

/// What follows an element whose opening tag has just been read, past any of the same tag nested
/// in it. `None` when it never closes.
pub(crate) fn after_element<'a>(after_open: &'a str, tag: &str) -> Option<&'a str> {
    let mut cursor = after_open;
    let mut depth = 1usize;
    while depth > 0 {
        let (close_start, close_end) = find_tag_start(cursor, tag, true)?;
        match find_tag_start(&cursor[..close_start], tag, false) {
            Some((start, end)) => {
                if !cursor[start..end].trim_end().ends_with("/>") {
                    depth += 1;
                }
                cursor = &cursor[end..];
            }
            None => {
                depth -= 1;
                cursor = &cursor[close_end..];
            }
        }
    }
    Some(cursor)
}

pub(crate) fn strip_tag_blocks(input: &str, tag: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((open_start, open_end)) = find_tag_start(rest, tag, false) {
        out.push_str(&rest[..open_start]);
        let after_open = &rest[open_end..];
        // Self-closing tag like `<script src="..." />`
        if rest[open_start..open_end].trim_end().ends_with("/>") {
            rest = after_open;
            continue;
        }
        if tag == "nav" {
            let Some(after) = after_element(after_open, tag) else {
                return out;
            };
            rest = after;
        } else if let Some((_, close_end)) = find_tag_start(after_open, tag, true) {
            rest = &after_open[close_end..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "br"
            | "li"
            | "ul"
            | "ol"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "tr"
            | "table"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "pre"
            | "blockquote"
            | "form"
            | "hr"
            | "dt"
            | "dd"
    )
}

fn convert_tags_to_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            out.push('<');
            out.push_str(after_lt);
            return out;
        };
        let inside = after_lt[..gt].trim();
        let name_part = inside.trim_start_matches('/').trim_start();
        let name_end = name_part
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(name_part.len());
        let tag_name = name_part[..name_end].to_ascii_lowercase();
        if is_block_tag(&tag_name) {
            out.push('\n');
        }
        rest = &after_lt[gt + 1..];
    }
    out.push_str(rest);
    out
}

pub(crate) fn strip_all_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after_lt = &rest[lt + 1..];
        let Some(gt) = after_lt.find('>') else {
            out.push('<');
            out.push_str(after_lt);
            return out;
        };
        let tag = after_lt[..gt].trim();
        if tag.eq_ignore_ascii_case("br")
            || tag.eq_ignore_ascii_case("br/")
            || tag.starts_with("br ")
        {
            out.push(' ');
        }
        rest = &after_lt[gt + 1..];
    }
    out.push_str(rest);
    out
}

/// Decodes named HTML/XML entities and decimal/hexadecimal numeric character references.
pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';')
            && semi > 0
            && semi <= 12
        {
            let entity = &after_amp[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(num) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    let ch = match entity.to_ascii_lowercase().as_str() {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "ndash" => "\u{2013}",
        "mdash" => "\u{2014}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "hellip" => "\u{2026}",
        "copy" => "\u{00a9}",
        "reg" => "\u{00ae}",
        "trade" => "\u{2122}",
        "bull" => "\u{2022}",
        "middot" => "\u{00b7}",
        _ => return None,
    };
    Some(ch.to_string())
}

// ---- YouTube watch & transcript extraction ----------------------------------------------------

fn is_valid_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Extracts an 11-character YouTube video ID from `youtube.com/watch`, `youtu.be`,
/// `youtube.com/shorts`, `youtube.com/live`, `youtube.com/embed`, or `youtube.com/v` URLs.
pub fn extract_youtube_video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let segs: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    if host == "youtu.be" {
        let candidate = segs.first().copied()?;
        return is_valid_youtube_id(candidate).then(|| candidate.to_string());
    }

    if !matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        return None;
    }

    match segs.first().copied() {
        Some("watch") => url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .filter(|v| is_valid_youtube_id(v)),
        Some("shorts" | "live" | "embed" | "v") => {
            let candidate = segs.get(1).copied()?;
            is_valid_youtube_id(candidate).then(|| candidate.to_string())
        }
        _ => None,
    }
}

#[derive(Debug, Default)]
struct YouTubeMetadata {
    title: Option<String>,
    author: Option<String>,
    length_seconds: Option<u64>,
    description: Option<String>,
}

impl YouTubeMetadata {
    fn merge_from_player_response(&mut self, player: &Value) {
        let Some(details) = player.get("videoDetails") else {
            return;
        };
        if self.title.is_none() {
            self.title = details
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if self.author.is_none() {
            self.author = details
                .get("author")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if self.length_seconds.is_none() {
            self.length_seconds = details.get("lengthSeconds").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            });
        }
        if self.description.is_none() {
            self.description = details
                .get("shortDescription")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptionTrack {
    base_url: String,
    language_code: String,
    kind: Option<String>,
}

fn extract_caption_tracks(player: &Value) -> Vec<CaptionTrack> {
    let Some(arr) = player
        .get("captions")
        .and_then(|c| c.get("playerCaptionsTracklistRenderer"))
        .and_then(|r| r.get("captionTracks"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let base_url = item
                .get("baseUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let language_code = item
                .get("languageCode")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .trim()
                .to_string();
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Some(CaptionTrack {
                base_url,
                language_code,
                kind,
            })
        })
        .collect()
}

fn is_english_lang(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    lower == "en" || lower.starts_with("en-") || lower.starts_with("en_")
}

fn select_caption_track(tracks: &[CaptionTrack]) -> Option<&CaptionTrack> {
    let is_asr = |t: &CaptionTrack| {
        t.kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case("asr"))
    };
    // 1. Non-ASR exact "en", then any non-ASR "en*"
    if let Some(t) = tracks
        .iter()
        .find(|t| !is_asr(t) && t.language_code.eq_ignore_ascii_case("en"))
    {
        return Some(t);
    }
    if let Some(t) = tracks
        .iter()
        .find(|t| !is_asr(t) && is_english_lang(&t.language_code))
    {
        return Some(t);
    }
    // 2. ASR exact "en", then any ASR "en*"
    if let Some(t) = tracks
        .iter()
        .find(|t| is_asr(t) && t.language_code.eq_ignore_ascii_case("en"))
    {
        return Some(t);
    }
    if let Some(t) = tracks
        .iter()
        .find(|t| is_asr(t) && is_english_lang(&t.language_code))
    {
        return Some(t);
    }
    // 3. First available track
    tracks.first()
}

fn extract_innertube_api_key(html: &str) -> Option<String> {
    let idx = html.find("\"INNERTUBE_API_KEY\"")?;
    let after = &html[idx + "\"INNERTUBE_API_KEY\"".len()..];
    let after_colon = after.trim_start().strip_prefix(':')?.trim_start();
    let after_quote = after_colon.strip_prefix('"')?;
    let end = after_quote.find('"')?;
    let key = after_quote[..end].trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(key.to_string())
}

fn extract_yt_initial_player_response(html: &str) -> Option<Value> {
    for marker in [
        "var ytInitialPlayerResponse",
        "window[\"ytInitialPlayerResponse\"]",
        "ytInitialPlayerResponse",
    ] {
        if let Some(raw_json) = extract_json_object_after(html, marker)
            && let Ok(val) = serde_json::from_str::<Value>(raw_json)
        {
            return Some(val);
        }
    }
    None
}

fn extract_json_object_after<'a>(haystack: &'a str, marker: &str) -> Option<&'a str> {
    let idx = haystack.find(marker)?;
    let after_marker = haystack[idx + marker.len()..].trim_start();
    let after_eq = after_marker.strip_prefix('=')?.trim_start();
    if !after_eq.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in after_eq.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&after_eq[..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parses YouTube timedtext XML captions (`<text start="...">` and `<p t="...">` formats),
/// decoding double-encoded HTML/XML entities cleanly.
pub fn parse_youtube_caption_xml(xml: &str) -> Vec<(u64, String)> {
    let text_segments = parse_xml_caption_elements(xml, "text", "start", false);
    if !text_segments.is_empty() {
        return text_segments;
    }
    parse_xml_caption_elements(xml, "p", "t", true)
}

fn parse_xml_caption_elements(
    xml: &str,
    tag: &str,
    time_attr: &str,
    time_is_ms: bool,
) -> Vec<(u64, String)> {
    let mut segments = Vec::new();
    let mut rest = xml;
    while let Some((open_start, open_end)) = find_tag_start(rest, tag, false) {
        let open_tag = &rest[open_start..open_end];
        let after_open = &rest[open_end..];
        if open_tag.trim_end().ends_with("/>") {
            rest = after_open;
            continue;
        }
        let Some((close_start, close_end)) = find_tag_start(after_open, tag, true) else {
            break;
        };
        let inner = &after_open[..close_start];
        rest = &after_open[close_end..];

        let Some(raw_time) = extract_xml_attr(open_tag, time_attr) else {
            continue;
        };
        let secs = if time_is_ms {
            let Ok(ms) = raw_time.trim().parse::<u64>() else {
                continue;
            };
            ms / 1000
        } else {
            let Ok(f) = raw_time.trim().parse::<f64>() else {
                continue;
            };
            if !f.is_finite() || f < 0.0 {
                0
            } else {
                f.floor() as u64
            }
        };

        let plain = strip_all_tags(inner);
        // Decode twice to handle YouTube's double-encoded entities such as `&amp;#39;`.
        let decoded = decode_html_entities(&decode_html_entities(&plain));
        let cleaned = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
        if !cleaned.is_empty() {
            segments.push((secs, cleaned));
        }
    }
    segments
}

fn extract_xml_attr<'a>(open_tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = open_tag.as_bytes();
    let alen = attr.len();
    let mut i = 0;
    while i + alen + 2 <= bytes.len() {
        let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if prev_ok
            && open_tag
                .get(i..i + alen)
                .is_some_and(|s| s.eq_ignore_ascii_case(attr))
        {
            let after_name = open_tag[i + alen..].trim_start();
            if let Some(after_eq) = after_name.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                if let Some(rest) = after_eq.strip_prefix('"')
                    && let Some(end) = rest.find('"')
                {
                    return Some(&rest[..end]);
                }
                if let Some(rest) = after_eq.strip_prefix('\'')
                    && let Some(end) = rest.find('\'')
                {
                    return Some(&rest[..end]);
                }
            }
        }
        i += 1;
    }
    None
}

fn format_timestamp(total_secs: u64) -> String {
    if total_secs >= 3600 {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        let secs = total_secs % 60;
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins:02}:{secs:02}")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn ctx(trust: Trust) -> ToolContext {
        ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        }
    }

    fn call(tools: &WebTools, trust: Trust, input: Value) -> ToolOutcome {
        tools.execute(
            &ToolCall {
                id: "c1".into(),
                name: "fetch_url".into(),
                input,
            },
            &ctx(trust),
        )
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn ok(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type".into(), content_type.into())],
                body: body.into(),
            }
        }

        fn redirect(location: &str) -> Self {
            Self {
                status: 302,
                headers: vec![("Location".into(), location.into())],
                body: Vec::new(),
            }
        }
    }

    fn spawn_mock_http(
        handler: impl Fn(&str, &str, &str) -> MockResponse + Send + Sync + 'static,
        max_requests: usize,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let target = parts.next().unwrap_or("/").to_string();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut req_body);
                }
                let body_str = String::from_utf8_lossy(&req_body).into_owned();
                let resp = handler(&method, &target, &body_str);
                let reason = match resp.status {
                    200 => "OK",
                    204 => "No Content",
                    302 => "Found",
                    404 => "Not Found",
                    _ => "Status",
                };
                let mut head = format!(
                    "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    resp.body.len()
                );
                for (k, v) in &resp.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&resp.body);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn trust_gate_refuses_stranger_and_acquaintance() {
        let tools = WebTools::new();
        for low in [Trust::Stranger, Trust::Acquaintance] {
            let out = call(&tools, low, json!({"url": "https://example.com"}));
            assert!(out.is_error, "expected error for {low:?}");
            assert!(
                out.content.contains("requires Friend or Family trust"),
                "{}",
                out.content
            );
        }
    }

    #[test]
    fn ssrf_guard_blocks_non_http_userinfo_loopback_private_metadata_v6_and_nat64() {
        let tools = WebTools::new();
        let blocked = [
            "file:///etc/passwd",
            "ftp://example.com/file.txt",
            "gopher://127.0.0.1:70/",
            "https://user:pass@example.com/",
            "http://127.0.0.1/",
            "http://127.255.255.254/",
            "http://2130706433/", // decimal 127.0.0.1
            "http://[::1]/",
            "http://localhost/",
            "http://sub.localhost/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[fe80::1]/",
            "http://100.64.0.1/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://0.0.0.0/",
            "http://[::]/",
            "http://224.0.0.1/",
            "http://192.0.2.1/",
            "http://198.18.0.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[64:ff9b::169.254.169.254]/",
            "http://[64:ff9b:1::1]/",
        ];
        for url in blocked {
            let out = call(&tools, Trust::Friend, json!({"url": url}));
            assert!(out.is_error, "URL should have been refused: {url}");
            assert!(
                out.content.contains("refused"),
                "expected refusal message for {url}, got: {}",
                out.content
            );
            // Family's turns open a private address and nothing else on this list.
            let private = url.starts_with("http://");
            assert_eq!(out.content.contains("needs Family trust"), private, "{url}");
        }

        // Public global IPs are permitted by `is_forbidden_ip`.
        assert!(!is_forbidden_ip("93.184.216.34".parse().unwrap()));
        assert!(!is_forbidden_ip(
            "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()
        ));
    }

    #[test]
    fn family_opens_an_address_on_its_own_network() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/" => MockResponse::redirect("/login"),
                _ => MockResponse::ok("text/plain", "router"),
            },
            2,
        );
        let tools = WebTools::new();
        let out = call(&tools, Trust::Family, json!({"url": base}));
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("router"), "{}", out.content);
        assert!(
            out.content.contains("not a public address"),
            "{}",
            out.content
        );
        handle.join().unwrap();

        // The host it named opens; another private one its page leads to doesn't.
        let (base, handle) = spawn_mock_http(
            |_, _, _| MockResponse::redirect("http://10.0.0.1/secret"),
            1,
        );
        let out = call(&tools, Trust::Family, json!({"url": base}));
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content
                .contains("redirects to http://10.0.0.1/secret: refused"),
            "{}",
            out.content
        );
        handle.join().unwrap();
        for url in ["file:///etc/passwd", "https://user:pass@10.0.0.1/"] {
            let out = call(&tools, Trust::Family, json!({"url": url}));
            assert!(out.is_error && out.content.contains("refused"), "{url}");
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nmade-up picture";

    #[test]
    fn a_link_to_a_picture_shows_it() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/big" => {
                    let mut big = PNG.to_vec();
                    big.resize(usize::try_from(MAX_IMAGE_BYTES).unwrap() + 1, 0);
                    MockResponse::ok("image/png", big)
                }
                _ => MockResponse::ok("application/octet-stream", PNG),
            },
            2,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        let seen = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/a.png")}),
        );
        assert!(!seen.is_error, "{}", seen.content);
        assert_eq!(seen.media.len(), 1);
        let ContentBlock::Media {
            handle: pixels,
            mime_type,
            ..
        } = &seen.media[0]
        else {
            panic!("{:?}", seen.media);
        };
        assert_eq!(mime_type, "image/png");
        assert_eq!(
            *pixels,
            format!("data:image/png;base64,{}", encode_base64(PNG))
        );
        let big = call(&tools, Trust::Friend, json!({"url": format!("{base}/big")}));
        assert!(
            big.is_error && big.content.contains("over 5 MiB"),
            "{big:?}"
        );
        handle.join().unwrap();
    }

    /// A chat without a shell was sent a private issue comment and couldn't see its pictures.
    #[test]
    fn family_opens_a_private_github_comment_with_its_pictures() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/one.png?jwt=key" => MockResponse::ok("image/png", PNG),
                "/two.png?jwt=key" => MockResponse::redirect("http://10.0.0.1/two.png"),
                _ => MockResponse::ok("text/html", "<p>signed out</p>"),
            },
            3,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        let body = format!(
            "<p>Here it is:</p><img src=\"{base}/one.png?jwt=key\" alt=\"The door\">\
             <img src=\"{base}/two.png?jwt=key\">"
        );
        tools.github = Box::new(move |path, _| match path {
            "repos/acme/app/issues/comments/42" => Ok(json!({
                "user": {"login": "sam"},
                "created_at": "2026-12-30T10:00:00Z",
                "html_url": "https://github.com/acme/app/issues/7#issuecomment-42",
                "body_html": body,
            })
            .to_string()),
            "repos/acme/app/issues/7" => Ok(json!({
                "title": "The door sticks", "state": "open", "comments": 1,
                "user": {"login": "sam"}, "created_at": "2026-12-29T10:00:00Z",
                "html_url": "https://github.com/acme/app/issues/7", "body_html": "<p>It does.</p>",
            })
            .to_string()),
            "repos/acme/app/issues/7/comments?per_page=100" => Ok(json!([{
                "user": {"login": "ana"}, "created_at": "2026-12-30T11:00:00Z",
                "html_url": "https://github.com/acme/app/issues/7#issuecomment-43",
                "body_html": format!("<img src=\"{base}/one.png?jwt=key\">"),
            }])
            .to_string()),
            other => Err(format!("Not Found: {other}")),
        });
        let link = "https://github.com/acme/app/issues/7";
        let seen = call(
            &tools,
            Trust::Family,
            json!({"url": format!("{link}#issuecomment-42")}),
        );
        assert!(!seen.is_error, "{}", seen.content);
        assert_eq!(
            seen.content,
            format!(
                "sam, 2026-12-30T10:00:00Z, {link}#issuecomment-42\n\nHere it is:\n\
                 [picture 1: The door][picture 2]\n[picture 2 couldn't be opened: it \
                 leads to an address that isn't public]"
            )
        );
        assert_eq!(seen.media.len(), 1);

        let whole = call(&tools, Trust::Family, json!({"url": link}));
        assert!(
            whole.content.starts_with("The door sticks (open)\nsam, "),
            "{}",
            whole.content
        );
        assert!(whole.content.contains("ana, "), "{}", whole.content);
        assert!(whole.content.ends_with("[picture 1]"));
        assert_eq!(whole.media.len(), 1);
        handle.join().unwrap();
    }

    #[test]
    fn only_family_reads_github_with_the_owners_sign_in() {
        let url = Url::parse("https://github.com/acme/app/issues/7").unwrap();
        for low in [Trust::Stranger, Trust::Acquaintance, Trust::Friend] {
            assert_eq!(through_gh(low, &url), None, "{low:?}");
        }
        assert!(through_gh(Trust::Family, &url).is_some());
    }

    /// Its address opens a private picture for anyone who has it.
    #[test]
    fn a_picture_that_fails_never_tells_its_address() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/one" => MockResponse::redirect("/two?X-Amz-Signature=secret"),
                _ => MockResponse {
                    status: 403,
                    headers: vec![],
                    body: Vec::new(),
                },
            },
            2,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        let text = format!("{}[picture 1: a door] after", "é".repeat(20));
        let one = [format!("{base}/one")];
        // The page ends inside the mark, and the next begins there.
        let (page, _) = tools.with_pictures(&text, &one, 0, 25);
        assert!(
            page.ends_with("[picture 1 couldn't be opened: HTTP 403]"),
            "{page}"
        );
        assert!(!page.contains("secret"));
        let (next, shown) = tools.with_pictures(&text, &one, 25, 25);
        assert!(shown.is_empty() && !next.contains("couldn't"), "{next}");
        handle.join().unwrap();
    }

    #[test]
    fn redirect_to_private_address_or_non_http_scheme_is_refused() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/to-meta" => MockResponse::redirect("http://169.254.169.254/latest/meta-data/"),
                "/to-rfc1918" => MockResponse::redirect("http://10.0.0.1/secret"),
                "/to-file" => MockResponse::redirect("file:///etc/passwd"),
                _ => MockResponse::ok("text/plain", "nope"),
            },
            3,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;

        for path in ["/to-meta", "/to-rfc1918", "/to-file"] {
            let out = call(
                &tools,
                Trust::Family,
                json!({"url": format!("{base}{path}")}),
            );
            assert!(out.is_error, "redirect {path} must fail");
            assert!(
                out.content.contains("refused"),
                "redirect {path} should be refused, got: {}",
                out.content
            );
        }
        handle.join().unwrap();
    }

    #[test]
    fn redirect_hop_limit_is_enforced() {
        let (base, handle) = spawn_mock_http(|_, _, _| MockResponse::redirect("/loop"), 6);
        let mut tools = WebTools::new();
        tools.allow_loopback = true;

        let out = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/loop")}),
        );
        assert!(out.is_error);
        assert!(
            out.content.contains("too many redirects"),
            "{}",
            out.content
        );
        handle.join().unwrap();
    }

    #[test]
    fn html_to_text_strips_boilerplate_decodes_entities_and_preserves_title() {
        let html = r#"<!doctype html>
        <html>
          <head>
            <title>Test &amp; Demo &#8212; Page</title>
            <style>body { color: red; }</style>
            <script>const secret = "drop me";</script>
          </head>
          <body>
            <!-- hidden comment -->
            <nav><a href="/">Home</a><nav><span>Subnav</span></nav></nav>
            <noscript>Enable JS</noscript>
            <main>
              <h1>Hello &quot;World&quot;</h1>
              <p>It&#39;s a &#x2014; sunny&nbsp;day.</p>
              <div>Second paragraph &lt;ok&gt;.</div>
            </main>
          </body>
        </html>"#;
        let text = html_to_text(html);
        assert!(text.starts_with("Test & Demo \u{2014} Page\n\n"), "{text}");
        assert!(text.contains("Hello \"World\""), "{text}");
        assert!(text.contains("It's a \u{2014} sunny day."), "{text}");
        assert!(text.contains("Second paragraph <ok>."), "{text}");
        for dropped in [
            "drop me",
            "color: red",
            "hidden comment",
            "Subnav",
            "Enable JS",
        ] {
            assert!(
                !text.contains(dropped),
                "should not contain `{dropped}`: {text}"
            );
        }
    }

    #[test]
    fn web_fetch_handles_html_json_plain_binary_and_pagination() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/page" => MockResponse::ok(
                    "text/html; charset=utf-8",
                    "<html><head><title>Article</title></head><body><p>Alpha</p><p>Beta</p></body></html>",
                ),
                "/data" => MockResponse::ok("application/json", r#"{"ok":true,"n":42}"#),
                "/long" => MockResponse::ok("text/plain", "abcdefghij0123456789"),
                "/img" => MockResponse::ok("image/png", vec![0x89, b'P', b'N', b'G']),
                "/captcha" => {
                    MockResponse::ok("text/html", "<form action=\"/errors/validateCaptcha\">")
                }
                _ => MockResponse {
                    status: 404,
                    headers: vec![],
                    body: Vec::new(),
                },
            },
            6,
        );
        let mut tools = WebTools::new().with_agent_name("slugger");
        tools.allow_loopback = true;

        let html_out = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/page")}),
        );
        assert!(!html_out.is_error, "{}", html_out.content);
        assert_eq!(html_out.content, "Article\n\nAlpha\n\nBeta");

        let json_out = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/data")}),
        );
        assert!(!json_out.is_error);
        assert_eq!(json_out.content, r#"{"ok":true,"n":42}"#);

        let page1 = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/long"), "offset": 0, "max_chars": 10}),
        );
        assert!(!page1.is_error);
        assert!(page1.content.starts_with("abcdefghij\n"));
        assert!(
            page1.content.contains("pass offset=10"),
            "{}",
            page1.content
        );

        let page2 = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/long"), "offset": 10, "max_chars": 10}),
        );
        assert!(!page2.is_error);
        assert_eq!(page2.content, "0123456789");

        let refused = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/captcha")}),
        );
        assert!(refused.is_error);
        assert!(
            refused.content.contains("Amazon refused this agent"),
            "{}",
            refused.content
        );

        let bin = call(&tools, Trust::Friend, json!({"url": format!("{base}/img")}));
        assert!(!bin.is_error);
        assert!(
            bin.content.contains("binary content not shown"),
            "{}",
            bin.content
        );

        handle.join().unwrap();
    }

    #[test]
    fn download_byte_cap_and_multibyte_utf8_pagination_work_cleanly() {
        let (base, handle) = spawn_mock_http(
            |_, path, _| match path {
                "/huge" => MockResponse::ok("text/plain", "a".repeat(200)),
                "/utf8" => MockResponse::ok("text/plain; charset=utf-8", "αβγδεζηθ"),
                _ => MockResponse::ok("text/plain", ""),
            },
            3,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        tools.max_bytes = 32;

        let cut = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/huge")}),
        );
        assert!(!cut.is_error, "{}", cut.content);
        assert!(
            cut.content.contains("download truncated at 32 bytes"),
            "{}",
            cut.content
        );

        tools.max_bytes = MAX_DOWNLOAD_BYTES;
        let u1 = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/utf8"), "offset": 0, "max_chars": 3}),
        );
        assert!(u1.content.starts_with("αβγ\n"), "{}", u1.content);
        assert!(u1.content.contains("pass offset=3"), "{}", u1.content);

        let u2 = call(
            &tools,
            Trust::Friend,
            json!({"url": format!("{base}/utf8"), "offset": 3, "max_chars": 5}),
        );
        assert_eq!(u2.content, "δεζηθ");

        handle.join().unwrap();
    }

    #[test]
    fn youtube_caption_track_ssrf_url_is_blocked_without_failing_metadata() {
        let (base, handle) = spawn_mock_http(
            |_, target, _| {
                if target == "/watch?v=SsrfCap1234" {
                    let player = json!({
                        "videoDetails": {
                            "title": "SSRF Caption Test",
                            "author": "Test Channel",
                            "lengthSeconds": "30"
                        },
                        "captions": {
                            "playerCaptionsTracklistRenderer": {
                                "captionTracks": [
                                    {
                                        "baseUrl": "http://169.254.169.254/latest/meta-data/",
                                        "languageCode": "en"
                                    }
                                ]
                            }
                        }
                    });
                    MockResponse::ok(
                        "text/html",
                        format!(
                            "<html><script>var ytInitialPlayerResponse = {player};</script></html>"
                        ),
                    )
                } else {
                    MockResponse {
                        status: 404,
                        headers: vec![],
                        body: Vec::new(),
                    }
                }
            },
            1,
        );
        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        tools.youtube_origin_override = Some(base);

        let out = call(
            &tools,
            Trust::Family,
            json!({"url": "https://www.youtube.com/watch?v=SsrfCap1234"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("Title: SSRF Caption Test"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("no captions available"),
            "{}",
            out.content
        );
        handle.join().unwrap();
    }

    #[test]
    fn youtube_video_id_extraction_covers_all_url_variants() {
        let valid = [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=42s",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?t=10",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
        ];
        for raw in valid {
            let u = Url::parse(raw).unwrap();
            assert_eq!(
                extract_youtube_video_id(&u).as_deref(),
                Some("dQw4w9WgXcQ"),
                "url={raw}"
            );
        }
        let non_video = [
            "https://www.youtube.com/",
            "https://www.youtube.com/@somechannel",
            "https://www.youtube.com/results?search_query=rust",
            "https://www.youtube.com/watch?v=tooshort",
            "https://example.com/watch?v=dQw4w9WgXcQ",
        ];
        for raw in non_video {
            let u = Url::parse(raw).unwrap();
            assert_eq!(extract_youtube_video_id(&u), None, "url={raw}");
        }
    }

    #[test]
    fn youtube_watch_innertube_and_caption_xml_work_end_to_end() {
        let seen = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let seen_clone = Arc::clone(&seen);

        // We need the mock server's own address inside the InnerTube JSON response's `baseUrl`,
        // so bind first and pass the address into the handler.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_server = base.clone();

        let handle = std::thread::spawn(move || {
            for _ in 0..9 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let target = parts.next().unwrap_or("/").to_string();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut req_body);
                }
                let body_str = String::from_utf8_lossy(&req_body).into_owned();
                *seen_clone
                    .lock()
                    .unwrap()
                    .entry(format!("{method} {target}"))
                    .or_default() += 1;

                let resp = if method == "GET" && target == "/watch?v=AbCdEf12345" {
                    let html = r#"<html><head><script>
                        ytcfg.set({"INNERTUBE_API_KEY":"TEST_KEY_99"});
                        var ytInitialPlayerResponse = {"videoDetails":{"title":"Rust Systems Talk","author":"Systems Channel","lengthSeconds":"125","shortDescription":"Deep dive; with semicolons."}};
                    </script></head><body>watch</body></html>"#;
                    MockResponse::ok("text/html", html)
                } else if method == "POST" && target == "/youtubei/v1/player?key=TEST_KEY_99" {
                    assert!(
                        body_str.contains("\"clientName\":\"ANDROID\""),
                        "{body_str}"
                    );
                    assert!(
                        body_str.contains("\"videoId\":\"AbCdEf12345\""),
                        "{body_str}"
                    );
                    let payload = json!({
                        "videoDetails": {
                            "title": "Rust Systems Talk",
                            "author": "Systems Channel",
                            "lengthSeconds": "125",
                            "shortDescription": "Deep dive; with semicolons."
                        },
                        "captions": {
                            "playerCaptionsTracklistRenderer": {
                                "captionTracks": [
                                    {
                                        "baseUrl": format!("{base_for_server}/api/timedtext?lang=es"),
                                        "languageCode": "es"
                                    },
                                    {
                                        "baseUrl": format!("{base_for_server}/api/timedtext?lang=en&kind=asr"),
                                        "languageCode": "en",
                                        "kind": "asr"
                                    },
                                    {
                                        "baseUrl": format!("{base_for_server}/api/timedtext?lang=en"),
                                        "languageCode": "en"
                                    }
                                ]
                            }
                        }
                    });
                    MockResponse::ok("application/json", payload.to_string())
                } else if method == "GET" && target == "/api/timedtext?lang=en" {
                    let xml = r#"<?xml version="1.0" encoding="utf-8" ?>
                        <transcript>
                            <text start="0.5" dur="3.0">Welcome &amp;#39;folks&amp;#39; to &amp;quot;Rust&amp;quot;!</text>
                            <text start="65.2" dur="4.1">Line two &amp;amp; beyond.</text>
                        </transcript>"#;
                    MockResponse::ok("application/xml", xml)
                } else if method == "GET" && target == "/watch?v=Srv3Vid6789" {
                    let player = json!({
                        "videoDetails": {
                            "title": "Srv3 Caption Demo",
                            "author": "Demo Author",
                            "lengthSeconds": "3665",
                            "shortDescription": "Long video with srv3 captions."
                        },
                        "captions": {
                            "playerCaptionsTracklistRenderer": {
                                "captionTracks": [
                                    {
                                        "baseUrl": format!("{base_for_server}/api/timedtext?fmt=srv3"),
                                        "languageCode": "en-US",
                                        "kind": "asr"
                                    }
                                ]
                            }
                        }
                    });
                    let html = format!(
                        "<html><script>var ytInitialPlayerResponse = {player};</script></html>"
                    );
                    MockResponse::ok("text/html", html)
                } else if method == "GET" && target == "/api/timedtext?fmt=srv3" {
                    let xml = r#"<timedtext format="3"><body>
                        <p t="5000" d="2000"><s>Hello </s><s>there &amp;#39;world&amp;#39;</s></p>
                        <p t="3661000" d="1500">Over one hour mark</p>
                    </body></timedtext>"#;
                    MockResponse::ok("application/xml", xml)
                } else if method == "GET" && target == "/watch?v=OembedVid12" {
                    MockResponse::ok("text/html", "<html><body>consent wall</body></html>")
                } else if method == "GET"
                    && target
                        == "/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DOembedVid12&format=json"
                {
                    MockResponse::ok(
                        "application/json",
                        json!({"title": "Fallback Title", "author_name": "Fallback Creator"})
                            .to_string(),
                    )
                } else {
                    MockResponse {
                        status: 404,
                        headers: vec![],
                        body: Vec::new(),
                    }
                };

                let head = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.status,
                    resp.headers
                        .first()
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("text/plain"),
                    resp.body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&resp.body);
                let _ = stream.flush();
            }
        });

        let mut tools = WebTools::new();
        tools.allow_loopback = true;
        tools.youtube_origin_override = Some(base);

        // Video 1: watch page + InnerTube POST + prefers non-ASR `en` over ASR `en` and `es`.
        let out = call(
            &tools,
            Trust::Family,
            json!({"url": "https://youtu.be/AbCdEf12345?t=10"}),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("Title: Rust Systems Talk"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("Channel: Systems Channel"),
            "{}",
            out.content
        );
        assert!(out.content.contains("Duration: 02:05"), "{}", out.content);
        assert!(
            out.content.contains("Deep dive; with semicolons."),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("Transcript (en, manual):"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("[00:00] Welcome 'folks' to \"Rust\"!"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("[01:05] Line two & beyond."),
            "{}",
            out.content
        );

        // Video 2: watch-page fallback + `<p t="...">` srv3 XML + hour timestamp + pagination.
        let out2 = call(
            &tools,
            Trust::Friend,
            json!({"url": "https://www.youtube.com/shorts/Srv3Vid6789", "offset": 0, "max_chars": 120}),
        );
        assert!(!out2.is_error, "{}", out2.content);
        assert!(
            out2.content.contains("Title: Srv3 Caption Demo"),
            "{}",
            out2.content
        );
        assert!(
            out2.content.contains("Duration: 1:01:05"),
            "{}",
            out2.content
        );
        assert!(out2.content.contains("pass offset=120"), "{}", out2.content);

        let full2 = call(
            &tools,
            Trust::Friend,
            json!({"url": "https://www.youtube.com/live/Srv3Vid6789"}),
        );
        assert!(!full2.is_error, "{}", full2.content);
        assert!(
            full2
                .content
                .contains("Transcript (en-US, auto-generated):"),
            "{}",
            full2.content
        );
        assert!(
            full2.content.contains("[00:05] Hello there 'world'"),
            "{}",
            full2.content
        );
        assert!(
            full2.content.contains("[1:01:01] Over one hour mark"),
            "{}",
            full2.content
        );

        // Video 3: watch page lacks player JSON -> falls back to oEmbed metadata gracefully.
        let out3 = call(
            &tools,
            Trust::Friend,
            json!({"url": "https://www.youtube.com/watch?v=OembedVid12"}),
        );
        assert!(!out3.is_error, "{}", out3.content);
        assert!(
            out3.content.contains("Title: Fallback Title"),
            "{}",
            out3.content
        );
        assert!(
            out3.content.contains("Channel: Fallback Creator"),
            "{}",
            out3.content
        );
        assert!(
            out3.content.contains("no captions available"),
            "{}",
            out3.content
        );

        let log = seen.lock().unwrap();
        assert_eq!(
            log.get("POST /youtubei/v1/player?key=TEST_KEY_99"),
            Some(&1)
        );
        assert_eq!(log.get("GET /api/timedtext?lang=en"), Some(&1));
        assert_eq!(log.get("GET /api/timedtext?lang=en&kind=asr"), None);
        drop(log);
        handle.join().unwrap();
    }
}
