//! Where a person who shares their location in Find My is now: from this Mac's Find My app, or
//! else from BlueBubbles.
//!
//! The app is read through macOS Accessibility: the words come exact, nothing moves the mouse, and
//! Find My may sit behind other windows. macOS must allow `sense-imessage` that, for Find My only.
//! The details it opens also hold "Share" and "Remove", so it presses things only by the names here.

use crate::api::BlueBubblesApi;
use crate::event::normalize_handle;
use serde_json::{Value, json};
use std::sync::{Mutex, PoisonError, TryLockError};
use std::time::Duration;

#[cfg(target_os = "macos")]
mod mac;

/// How long one read looks, its wait for another one included. 50 s: Claude 2026-12-22, so its
/// reason reaches `whereabouts`, which waits 80; reads took 6 to 22 s on two Macs (measured 2026-12-24).
const LOOK: Duration = Duration::from_secs(50);
/// How long a place holds before it is taken, as it gets finer while it loads (the town, then the
/// building). 3 s: Slugger 2026-12-24, from watching it load; judgment.
const HOLDS: Duration = Duration::from_secs(3);
/// How long after the first person in the list one who isn't there is said to be missing: it draws
/// everyone within seconds. 5 s: Slugger 2026-12-24; judgment.
const DRAWN: Duration = Duration::from_secs(5);
/// How long after Find My was opened one that isn't running, or has no window, is opened once more.
/// 10 s: Claude 2026-12-29; judgment, so that a slow start isn't opened twice and the 40 s left
/// outlast the slowest read measured (22 s, at `LOOK`).
const REOPEN: Duration = Duration::from_secs(10);

/// How long BlueBubbles gets to say where someone is. 10 s: Claude 2026-12-29; judgment, so that a
/// read that used all its time still answers `whereabouts` within its 80 s.
const BRIDGE: Duration = Duration::from_secs(10);

/// One thing Find My shows. Those inside it follow it, at a greater `depth`.
#[derive(Clone, Default)]
pub struct Shown {
    pub id: String,
    pub words: String,
    pub button: bool,
    pub depth: usize,
    /// What it can be asked to do.
    pub actions: Vec<String>,
}

/// Why Find My shows nothing.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Blank {
    #[error("Find My isn't running, even after it was opened")]
    NotRunning,
    /// macOS may leave out a window that is in another Space; Apple's documentation doesn't say.
    #[error("macOS lists no window for Find My: it has none open, or has it in another Space")]
    NoWindow,
    #[error("Find My is running but isn't answering; trying again in a few minutes may work")]
    NotAnswering,
    #[error("Find My took too long to open or answer; trying again in a few minutes may work")]
    Late,
    /// Which of those it is couldn't be told.
    #[error("{0}")]
    Unknown(String),
}

/// The Find My app of the account this runs in.
pub trait App {
    /// Opens `link` in it, or just the app, behind the other windows. It gives up at `until`.
    fn open(&self, link: Option<&str>, until: Duration) -> Result<(), String>;
    /// All it shows now, or why that is nothing. It asks nothing more after `until`.
    fn shown(&self, until: Duration) -> Result<Vec<Shown>, Blank>;
    /// Has the thing at this place in the last [`App::shown`] do `action`.
    fn act(&self, at: usize, action: &str);
    fn quit(&self);
    fn wait(&self, time: Duration);
    /// The time since it was made.
    fn now(&self) -> Duration;
}

/// The place of the person with `handles` (phone numbers and emails), who may be shown as `name`:
/// `{place, status, source, read_at}`. The error says what each source answered.
pub fn locate(
    api: &BlueBubblesApi,
    app: Result<&dyn App, String>,
    handles: &[String],
    name: &str,
) -> Result<Value, String> {
    let app = match app.and_then(|app| read(app, handles, name)) {
        Ok(found) => return Ok(found),
        Err(why) => why,
    };
    let bridge = match api.find_my_friends(BRIDGE) {
        Ok(friends) => match friends.iter().find_map(|f| from_bridge(f, handles)) {
            Some(found) => return Ok(found),
            None => "has no location for them".to_string(),
        },
        Err(e) => e.message,
    };
    Err(format!("Find My app: {app}; BlueBubbles: {bridge}"))
}

/// Whether macOS lets this program read Find My, or what gives it that.
pub fn allowed() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if !macos_accessibility_client::accessibility::application_is_trusted() {
        return Err(
            "macOS doesn't let `sense-imessage` read Find My. Add it for Find My, Always, in \
             System Settings > Privacy & Security > System & App Protection Override \
             (Accessibility before macOS 27)"
                .into(),
        );
    }
    Ok(())
}

/// This Mac's Find My app, or why it can't be read.
pub fn this_macs() -> Result<Box<dyn App>, String> {
    #[cfg(target_os = "macos")]
    return mac::FindMy::new().map(|app| Box::new(app) as Box<dyn App>);
    #[cfg(not(target_os = "macos"))]
    Err("it runs only on a Mac".into())
}

/// Reads the person's place, one read at a time, and quits Find My, which grows past 2 GB in two
/// hours when left open (measured 2026-12-22).
fn read(app: &dyn App, handles: &[String], name: &str) -> Result<Value, String> {
    let until = app.now() + LOOK;
    let _one = READING.lock().unwrap_or_else(PoisonError::into_inner);
    if app.now() >= until {
        return Err("it was busy with another request; try again".into());
    }
    let found = look(app, handles, name, until);
    app.quit();
    found
}

static READING: Mutex<()> = Mutex::new(());

/// Quits the Find My of a read that this process won't live to finish.
pub fn stop() {
    if matches!(READING.try_lock(), Err(TryLockError::WouldBlock))
        && let Ok(app) = this_macs()
    {
        app.quit();
    }
}

/// The same number or email, or name. Numbers go by every digit when both carry a country code,
/// else by the last ten.
fn same(a: &str, b: &str) -> bool {
    let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
    let (x, y) = (digits(a), digits(b));
    if a.contains('@') || x.len() < 10 {
        return a.to_lowercase() == b.to_lowercase();
    }
    let last = |s: &str| s[s.len().saturating_sub(10)..].to_string();
    match a.starts_with('+') && b.starts_with('+') {
        true => x == y,
        false => last(&x) == last(&y),
    }
}

/// What it shows stays out of the errors: it is other people's names and places.
fn look(app: &dyn App, handles: &[String], name: &str, until: Duration) -> Result<Value, String> {
    let is_handle = |shown: &str| handles.iter().any(|h| same(h, shown));
    let is_name = |shown: &str| !name.is_empty() && same(name, shown);
    let mut tries = handles.iter().cycle();
    let (mut place_since, mut listed) = ((String::new(), app.now()), None);
    let mut why = Blank::Late.to_string();
    app.open(None, until)?;
    let (opened, mut reopened) = (app.now(), false);
    while app.now() < until {
        app.wait(Duration::from_millis(500));
        let shown = app.shown(until);
        let now = app.now();
        let shown = match shown {
            Ok(shown) => shown,
            // What it said before its time was up says more.
            Err(Blank::Late) => break,
            Err(blank) => {
                why = blank.to_string();
                // Its list may load anew.
                listed = None;
                let closed = matches!(blank, Blank::NotRunning | Blank::NoWindow);
                if closed && !reopened && now - opened > REOPEN {
                    // Should this fail, the first opening may still bring it up.
                    let _ = app.open(None, until);
                    reopened = true;
                }
                continue;
            }
        };
        let find = |id: &str| shown.iter().position(|s| s.id == id);
        // Someone's details are open.
        if let Some(close) = find("Close") {
            why = "it lists them but showed no place".into();
            let words = |id: &str| find(id).map_or("", |at| &shown[at].words).to_string();
            // The heading is a group; its text is the first thing in it with words.
            let head = find("PrimaryLabel").map(|at| {
                let inside = shown[at + 1..]
                    .iter()
                    .take_while(|s| s.depth > shown[at].depth);
                let mut all = std::iter::once(&shown[at]).chain(inside);
                all.find(|s| !s.words.is_empty()).map_or("", |s| &s.words)
            });
            let head = head.unwrap_or_default();
            if !is_handle(head) && !is_name(head) {
                app.act(close, "AXPress");
                continue;
            }
            let (place, status) = (words("SecondaryLabel"), words("TertiaryLabel"));
            if place != place_since.0 {
                place_since = (place.clone(), now);
            }
            if place.is_empty() || status.is_empty() || now - place_since.1 < HOLDS {
                continue;
            }
            return Ok(json!({
                "who": head,
                "matched_by": if is_handle(head) { "number or email" } else { "name only" },
                "place": place,
                "status": status,
                "source": "Find My app",
                "read_at": jiff::Timestamp::from_second(jiff::Timestamp::now().as_second())
                    .unwrap_or_default().to_string(),
            }));
        }
        // After an update its own welcome sheets hide the list until they are answered.
        let button = |name| shown.iter().position(|s| s.button && s.words == name);
        if let Some(past) = button("Not Now").or_else(|| button("Continue")) {
            why = "a What's New sheet covers its list of people".into();
            app.act(past, "AXPress");
            continue;
        }
        why = "its list of people did not load".into();
        // "Name · 16 mi · ...", with a plain or a no-break space before each dot.
        let title = |row: &Shown| {
            let name = row.words.split('·').next().unwrap_or_default();
            name.trim().to_string()
        };
        let rows: Vec<_> = (0..shown.len())
            .filter(|at| shown[*at].id == "ListEntityRow")
            .collect();
        let named = rows.iter().copied();
        let named: Vec<_> = named.filter(|at| is_name(&title(&shown[*at]))).collect();
        let mut known = rows.iter().copied();
        let known = known.find(|at| is_handle(&title(&shown[*at])));
        let row = match (known, &named[..]) {
            (Some(row), _) | (None, &[row]) => row,
            (None, [_, _, ..]) => return Err("it lists more than one person by that name".into()),
            (None, []) if rows.is_empty() => continue,
            (None, []) => {
                why = "they are not in its list of people who share with you".into();
                if now - *listed.get_or_insert(now) > DRAWN {
                    break;
                }
                continue;
            }
        };
        why = "it lists them but their details did not open".into();
        let details = |a: &&String| a.starts_with("Name:Open Details\n");
        if let Some(open) = shown[row].actions.iter().find(details) {
            app.act(row, open);
        } else if let Some(handle) = tries.next() {
            // A row offers its details only once picked, and the link picks it by the handle they
            // share from.
            app.open(Some(&format!("findmyfriends://friend/{handle}")), until)?;
        }
        app.wait(Duration::from_secs(1));
    }
    Err(why)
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
