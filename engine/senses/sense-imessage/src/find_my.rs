//! Where a person who shares their location in Find My is now: from the Find My app, through
//! the reader in `find-my/`, or else from BlueBubbles.

use crate::api::BlueBubblesApi;
use crate::event::normalize_handle;
use serde_json::{Value, json};
use std::path::Path;

/// Where `find-my/install.sh` has launchd listen for the reader.
pub const READER_SOCKET: &str = "/Users/Shared/bot.ouro.find-my.sock";

/// The reader ends by itself at 55 seconds, its place in line included.
#[cfg(unix)]
const READER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The place of the person with `handles` (phone numbers and emails), who may be shown as `name`:
/// `{place, status, source, read_at}`. The error says what each source answered.
pub fn locate(
    api: &BlueBubblesApi,
    reader: &Path,
    handles: &[String],
    name: &str,
) -> Result<Value, String> {
    let app = match ask_reader(reader, handles, name) {
        Ok(found) => return Ok(found),
        Err(why) => why,
    };
    let bridge = match api.find_my_friends() {
        Ok(friends) => match friends.iter().find_map(|f| from_bridge(f, handles)) {
            Some(found) => return Ok(found),
            None => "has no location for them".to_string(),
        },
        Err(e) => e.message,
    };
    Err(format!("Find My app: {app}; BlueBubbles: {bridge}"))
}

#[cfg(unix)]
fn ask_reader(reader: &Path, handles: &[String], name: &str) -> Result<Value, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let ask = || {
        let mut line = String::new();
        let mut stream = UnixStream::connect(reader)?;
        stream.set_read_timeout(Some(READER_WAIT))?;
        let who = [name].into_iter().chain(handles.iter().map(String::as_str));
        let who = who.map(|w| w.replace(['\t', '\n'], " "));
        writeln!(stream, "{}", who.collect::<Vec<_>>().join("\t"))?;
        BufReader::new(stream).read_line(&mut line)?;
        Ok::<_, std::io::Error>(line)
    };
    let line = ask().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            "its reader isn't installed (sense-imessage's find-my/install.sh)".to_string()
        }
        kind => format!("its reader didn't answer ({kind})"),
    })?;
    let mut said: Value =
        serde_json::from_str(&line).map_err(|_| "its reader stopped early".to_string())?;
    if let Some(why) = said["error"].as_str() {
        return Err(why.into());
    }
    said["source"] = json!("Find My app");
    Ok(said)
}

#[cfg(not(unix))]
fn ask_reader(_: &Path, _: &[String], _: &str) -> Result<Value, String> {
    Err("it runs only on a Mac".into())
}

/// A friend as BlueBubbles lists them, when it is this person and has a place.
fn from_bridge(friend: &Value, handles: &[String]) -> Option<Value> {
    let handle = normalize_handle(friend["handle"].as_str()?);
    if !handles.iter().any(|h| normalize_handle(h) == handle) {
        return None;
    }
    let (lat, lon) = (
        friend["coordinates"][0].as_f64()?,
        friend["coordinates"][1].as_f64()?,
    );
    // BlueBubbles gives 0,0 for a person it has not heard from.
    if lat == 0.0 && lon == 0.0 {
        return None;
    }
    let address = ["long_address", "short_address"]
        .iter()
        .find_map(|k| friend[*k].as_str().filter(|a| !a.trim().is_empty()));
    let seen = friend["last_updated"].as_i64();
    let seen = seen.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
    Some(json!({
        "place": address.map_or(format!("{lat:.4},{lon:.4}"), |a| format!("{a} ({lat:.4},{lon:.4})")),
        "status": friend["status"],
        "read_at": seen.map(|t| t.to_string()),
        "source": "BlueBubbles",
    }))
}
