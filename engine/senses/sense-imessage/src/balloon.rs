//! iMessage app messages (Find My, Apple Cash, Photos, Wallet, Polls, business chat, any
//! third-party app) as one line the agent can read.
//!
//! BlueBubbles sends an app message as `balloonBundleId`
//! `com.apple.messages.MSMessageExtensionBalloonPlugin:<team>:<app>` with only a placeholder
//! character for text. What the bubble shows is in the message's `payloadData`: the app's
//! NSKeyedArchiver archive, which BlueBubbles decodes to JSON only when asked
//! (`GET api/v1/message/<guid>?with=payloadData`, see [`needs_payload`]). Every app gets the same
//! line, `[<app>: <Apple's summary of the bubble> <link>]`; Find My's shared location is
//! unzipped from the archive's URL into coordinates instead. An archive that says nothing still
//! names the app and says it couldn't be read, so the agent asks rather than guesses.

use base64::Engine;
use serde_json::Value;

const APP_BALLOON: &str = "com.apple.messages.MSMessageExtensionBalloonPlugin:";

/// The app behind an app message (`com.apple.findmy.FindMyMessagesApp`), or `None` for any other
/// message, link previews included.
pub fn app_bundle(data: &serde_json::Map<String, Value>) -> Option<&str> {
    let id = data
        .get("balloonBundleId")?
        .as_str()?
        .strip_prefix(APP_BALLOON)?;
    Some(id.rsplit_once(':').map_or(id, |(_, app)| app))
}

/// Whether this webhook is an app message whose archive BlueBubbles left out.
pub fn needs_payload(body: &Value) -> Option<&str> {
    let data = body.get("data")?.as_object()?;
    app_bundle(data)?;
    let missing = data.get("payloadData").is_none_or(Value::is_null);
    missing.then(|| data.get("guid")?.as_str()).flatten()
}

/// The line the agent reads for an app message, from BlueBubbles' decoded archive if any.
pub fn describe(app: &str, payload: Option<&Value>) -> String {
    let root = payload.map(Archive::new);
    let field = |key: &str| root.as_ref().and_then(|a| a.field(&[key]));
    let name = field("an")
        .and_then(clean)
        .unwrap_or_else(|| app.to_string());
    let url = root.as_ref().and_then(|a| a.field(&["URL", "NS.relative"]));
    if let Some(line) = url.and_then(find_my_location) {
        return line;
    }
    let summary = field("ldtext").and_then(clean).or_else(|| {
        let captions: Vec<String> = ["caption", "subcaption", "secondary-subcaption"]
            .iter()
            .filter_map(|k| root.as_ref()?.field(&["userInfo", k]).and_then(clean))
            .collect();
        (!captions.is_empty()).then(|| captions.join(", "))
    });
    let link = url.filter(|u| u.starts_with("https://") || u.starts_with("http://"));
    match (summary, link) {
        (Some(s), Some(l)) => format!("[{name}: {s} {l}]"),
        (Some(s), None) => format!("[{name}: {s}]"),
        (None, Some(l)) => format!("[{name}: {l}]"),
        (None, None) => format!("[{name} message: its contents can't be read here]"),
    }
}

/// A keyed archive as BlueBubbles serializes it: `$objects`, with `{"UID": n}` pointing into it.
struct Archive<'a> {
    objects: &'a [Value],
}

impl<'a> Archive<'a> {
    fn new(payload: &'a Value) -> Self {
        let archive = payload
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or(payload);
        let objects = archive["$objects"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        Self { objects }
    }

    fn resolve(&self, v: &'a Value) -> &'a Value {
        let uid = v.get("UID").and_then(Value::as_u64);
        uid.and_then(|i| self.objects.get(usize::try_from(i).ok()?))
            .unwrap_or(v)
    }

    /// The string at `path` from the root object, following dictionary keys and plain fields.
    fn field(&self, path: &[&str]) -> Option<&'a str> {
        let mut at = self.objects.get(1)?;
        for key in path {
            at = match (at.get("NS.keys"), at.get("NS.objects")) {
                (Some(Value::Array(keys)), Some(Value::Array(vals))) => {
                    let i = keys
                        .iter()
                        .position(|k| self.resolve(k).as_str() == Some(key))?;
                    self.resolve(vals.get(i)?)
                }
                _ => self.resolve(at.get(*key)?),
            };
        }
        at.as_str()
    }
}

/// Apple's text with its no-break and thin spaces made plain; `None` when blank.
fn clean(raw: &str) -> Option<String> {
    let line = raw
        .split(|c: char| c.is_whitespace())
        .filter(|w| !w.is_empty());
    let line = line.collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then_some(line)
}

/// Find My zips the shared location as raw-deflate JSON, base64 without padding, into the
/// `FindMyMessagePayloadZippedDataKey` query parameter of the archive's URL.
fn find_my_location(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    let (_, zipped) = url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "FindMyMessagePayloadZippedDataKey")?;
    // Form decoding reads `+` as a space; this is base64, which has no spaces.
    let b64: String = (zipped.trim_end_matches('=').chars())
        .map(|c| match c {
            ' ' | '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    let deflated = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(b64)
        .ok()?;
    let json = miniz_oxide::inflate::decompress_to_vec_with_limit(&deflated, 64 * 1024).ok()?;
    let share: Value = serde_json::from_slice(&json).ok()?;
    let loc = share.get("initialLocation")?;
    let (lat, lon) = (loc["latitude"].as_f64()?, loc["longitude"].as_f64()?);
    let mut line = format!("[shared location: {lat:.4},{lon:.4}");
    if let Some(m) = loc["horizontalAccuracy"].as_f64().filter(|m| *m >= 0.0) {
        line += &format!(" ±{m:.0}m");
    }
    // Under half a metre a second is standing still; Apple sends -1 when it doesn't know.
    if let Some(speed) = loc["speed"].as_f64().filter(|s| *s >= 0.5) {
        line += &format!(", moving {speed:.1} m/s");
    }
    #[allow(clippy::cast_possible_truncation)]
    let at = loc["timestamp"].as_f64().map(|t| t.round() as i64);
    if let Some(at) = at.and_then(|t| jiff::Timestamp::from_second(t).ok()) {
        line += &format!(", at {at}");
    }
    let duration = share
        .pointer("/kind/share/duration")
        .and_then(Value::as_object);
    if let Some(d) = duration.and_then(|d| d.keys().next()) {
        line += match d.as_str() {
            "indefinitely" => "; sharing indefinitely",
            "oneHour" => "; sharing for an hour",
            "endOfDay" => "; sharing until the end of the day",
            other => return Some(format!("{line}; sharing ({other})]")),
        };
    }
    Some(line + "]")
}
