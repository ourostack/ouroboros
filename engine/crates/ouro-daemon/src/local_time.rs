//! People's local time, so the agent never works out someone's clock from UTC in its head: the
//! time in their zone, the part of their day, and how long since they last wrote. It is only ever
//! information: nothing waits because of it.
//!
//! A person's zone comes from their rhythm, `friends/_rhythms/<friend id>.json`, which the friends
//! layer keeps as it observes them (`timeZone` in IANA form). The owner's zone falls back to this
//! machine's, which is theirs; anyone else's is shown as not known rather than guessed.

use crate::friend_context::FriendRoster;
use crate::proprioception::shown::{Shown, plain};
use jiff::Timestamp;
use jiff::fmt::temporal::Pieces;
use jiff::tz::TimeZone;
use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::turn::NewsStep;
use ouro_core::{Clock, Trust, TurnClock};
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord, StaticFriends};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;

/// A person's rhythm as the friends layer records it. Empty when there is no file yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rhythm {
    pub time_zone: Option<String>,
}

/// `friends/_rhythms/<friend_id>.json` under `bundle_root`, or an empty rhythm.
pub fn rhythm(bundle_root: &Path, friend_id: &str) -> Rhythm {
    let Some(path) = rhythm_path(bundle_root, friend_id) else {
        return Rhythm::default();
    };
    let Some(v) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Rhythm::default();
    };
    Rhythm {
        time_zone: v["timeZone"]
            .as_str()
            .filter(|z| TimeZone::get(z).is_ok())
            .map(str::to_string),
    }
}

fn rhythm_path(bundle_root: &Path, friend_id: &str) -> Option<std::path::PathBuf> {
    let safe = !friend_id.is_empty()
        && !friend_id.starts_with('.')
        && friend_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    safe.then(|| {
        bundle_root
            .join("friends")
            .join("_rhythms")
            .join(format!("{friend_id}.json"))
    })
}

/// Records where `friend_id` is in time, in the rhythm file the friends layer shares: their
/// `time_zone`. `source` is `agent` (the agent's own judgement,
/// written as inferred), `person` (they said so) or `sense` (their device reported it), both
/// written as stated. The agent's judgement never replaces what the person or a sense stated.
/// Every other field in the file is kept, and the file is replaced whole, never half-written.
pub(crate) fn set_zone(
    bundle_root: &Path,
    friend_id: &str,
    name: &str,
    time_zone: &str,
    source: &str,
    now_ms: u64,
) -> Result<Value, String> {
    let path = rhythm_path(bundle_root, friend_id)
        .ok_or_else(|| format!("`{friend_id}` isn't a friend id"))?;
    if TimeZone::get(time_zone).is_err() {
        return Err(format!(
            "`{time_zone}` isn't an IANA time zone; use a name like `America/Los_Angeles`, \
             `Europe/London` or `Asia/Tokyo` (for a bare offset, `Etc/GMT+8` is UTC-8)"
        ));
    }
    let basis = match source {
        "agent" => "inferred",
        "person" | "sense" => "stated",
        other => {
            return Err(format!(
                "`source` is `agent` (your judgement), `person` (they told you) or `sense` (their \
                 device reported it), not `{other}`"
            ));
        }
    };
    let mut file: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({"schemaVersion": 1, "friendId": friend_id}));
    if basis == "inferred" && file["timeZoneBasis"] == "stated" && file["timeZone"] != time_zone {
        return Err(format!(
            "{name}'s zone is {}, which {} stated, so your judgement doesn't replace it. If {name} \
             told you they've moved, pass `source: \"person\"`.",
            file["timeZone"].as_str().unwrap_or("?"),
            if file["timeZoneSource"] == "sense" {
                "their device"
            } else {
                "they"
            },
        ));
    }
    // A guess that agrees with a stated zone leaves it stated.
    if !(basis == "inferred" && file["timeZoneBasis"] == "stated") {
        file["timeZone"] = time_zone.into();
        file["timeZoneBasis"] = basis.into();
        file["timeZoneSource"] = source.into();
    }
    let ts = Timestamp::from_millisecond(i64::try_from(now_ms).unwrap_or(0)).unwrap_or_default();
    file["updatedAt"] = ts.to_string().into();
    let dir = path.parent().ok_or("no rhythm folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{friend_id}.{}.{now_ms}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{file:#}\n")).map_err(|e| format!("cannot write: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace the rhythm file: {e}"))?;
    let r = rhythm(bundle_root, friend_id);
    Ok(serde_json::json!({
        "friend": name,
        "time_zone": file["timeZone"],
        "basis": file["timeZoneBasis"],
        "their_time_now": clock(now_ms, &r, false).map(|c| c.line(&format!("{name}'s"))),
    }))
}

/// Drops the quiet hours stored in `friends/_rhythms/*.json` by builds that held messages for
/// them. Returns how many files changed; a file that can't be read or written is added to `errors`
/// and the rest are still done.
pub(crate) fn drop_quiet_hours(bundle_root: &Path, errors: &mut Vec<String>) -> usize {
    let Ok(entries) = std::fs::read_dir(bundle_root.join("friends").join("_rhythms")) else {
        return 0;
    };
    let mut changed = 0;
    for path in entries.flatten().map(|entry| entry.path()) {
        match drop_quiet_hours_in(&path) {
            Ok(did) => changed += usize::from(did),
            Err(e) => errors.push(format!(
                "cannot drop quiet hours in {}: {e}",
                path.display()
            )),
        }
    }
    changed
}

fn drop_quiet_hours_in(path: &Path) -> std::io::Result<bool> {
    let Some(id) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
    else {
        return Ok(false);
    };
    let Ok(Value::Object(mut file)) = serde_json::from_slice(&std::fs::read(path)?) else {
        return Ok(false);
    };
    let before = file.len();
    file.retain(|key, _| !key.starts_with("quietHours"));
    if file.len() == before {
        return Ok(false);
    }
    let tmp = path.with_file_name(format!(".{id}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{:#}\n", Value::Object(file)))?;
    std::fs::rename(&tmp, path)?;
    Ok(true)
}

/// The zone `name` means: an IANA zone, or a friend (id or full name) whose zone is known, so the
/// agent can say "9am in Sam's time". A name that could mean two friends is refused. Returns the
/// zone and whose time it is.
pub(crate) fn zone_named(root: Option<&Path>, name: &str) -> Result<(TimeZone, String), String> {
    if let Ok(tz) = TimeZone::get(name) {
        return Ok((tz, name.to_string()));
    }
    // A guest's turn can read this error and the name in the reply, so only an exact id or full
    // name is looked up, and the error names nobody.
    let friend = root
        .and_then(|root| FriendRoster::load(root).resolve_reference(name).ok())
        .filter(|f| f.id == name || f.display_name().eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            format!(
                "`{name}` is neither an IANA time zone (like `America/Los_Angeles`) nor the id or \
                 full name of just one friend"
            )
        })?;
    let zone = root
        .map(|root| rhythm(root, &friend.id))
        .and_then(|r| r.time_zone);
    let tz = zone
        .as_deref()
        .and_then(|z| TimeZone::get(z).ok())
        .ok_or_else(|| {
            format!(
                "{}'s time zone isn't known yet: set it with set_time_zone, or pass an IANA zone",
                friend.display_name()
            )
        })?;
    Ok((tz, format!("{}'s time", friend.display_name())))
}

/// A local time in `tz` as UTC milliseconds: `HH:MM` (24-hour) or `9am`/`9:30pm` is its next
/// occurrence after `now_ms`; `YYYY-MM-DDTHH:MM[:SS]` is that wall-clock time. A time skipped
/// by a daylight-saving jump lands just after it. `field` is the input an error names.
pub(crate) fn local_time_ms(
    tz: &TimeZone,
    field: &str,
    text: &str,
    now_ms: u64,
) -> Result<u64, String> {
    let bad = || {
        format!(
            "`{field}` `{text}` with `time_zone`: give a local time like `09:00`, `9am` or \
             `2026-12-21T09:00`"
        )
    };
    let to_ms = |dt: jiff::civil::DateTime| -> Result<u64, String> {
        let at = tz.to_zoned_datetime(dt).map_err(|e| e.to_string())?;
        u64::try_from(at.timestamp().as_millisecond()).map_err(|e| e.to_string())
    };
    if let Ok(pieces) = Pieces::parse(text) {
        // jiff's civil parser drops these, which would move the time without a word.
        if pieces.offset().is_some() || pieces.time_zone_annotation().is_some() {
            return Err(format!(
                "`{field}` `{text}` names its own zone as well as `time_zone`: give a local time \
                 like `2026-12-21T09:00`"
            ));
        }
        let time = pieces.time().unwrap_or_else(jiff::civil::Time::midnight);
        return to_ms(pieces.date().to_datetime(time));
    }
    let lower = text.to_ascii_lowercase();
    let (clock, pm) = match (lower.strip_suffix("am"), lower.strip_suffix("pm")) {
        (Some(c), _) => (c.trim(), Some(false)),
        (_, Some(c)) => (c.trim(), Some(true)),
        _ => (lower.as_str(), None),
    };
    let (h, m) = clock.split_once(':').unwrap_or((clock, "0"));
    let (mut hour, minute): (i8, i8) =
        (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    match pm {
        Some(_) if !(1..=12).contains(&hour) => return Err(bad()),
        Some(pm) => hour = hour % 12 + if pm { 12 } else { 0 },
        None if !text.contains(':') => return Err(bad()),
        None => {}
    }
    let time = jiff::civil::Time::new(hour, minute, 0, 0).map_err(|_| bad())?;
    let now = Timestamp::from_millisecond(i64::try_from(now_ms).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?
        .to_zoned_datetime(tz.clone());
    let mut day = now.date();
    loop {
        let at = to_ms(day.to_datetime(time))?;
        if at > now_ms {
            return Ok(at);
        }
        day = day.tomorrow().map_err(|e| e.to_string())?;
    }
}

/// `at_ms` as a wall-clock time in `tz`, for a tool's reply: `Mon 21 Dec 9:00am (Sam's time)`.
pub(crate) fn local_label(tz: &TimeZone, at_ms: u64, whose: &str) -> String {
    let Ok(ts) = Timestamp::from_millisecond(i64::try_from(at_ms).unwrap_or(i64::MAX)) else {
        return String::new();
    };
    let at = ts.to_zoned_datetime(tz.clone());
    format!("{} ({whose})", at.strftime("%a %-d %b %-I:%M%P"))
}

/// Morning, afternoon, evening or night, for a local hour.
pub fn part_of_day(hour: u8) -> &'static str {
    match hour {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=20 => "evening",
        _ => "night",
    }
}

/// Someone's clock at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonClock {
    /// `Sat 20 Dec 11:30pm`.
    pub when: String,
    pub part: &'static str,
    /// The IANA zone, or `this machine's zone` when it came from the machine.
    pub zone: String,
}

impl PersonClock {
    /// `Sat 20 Dec 11:30pm, night (America/Los_Angeles, Pat's time)`.
    pub fn line(&self, whose: &str) -> String {
        format!("{}, {} ({}, {whose} time)", self.when, self.part, self.zone)
    }
}

/// `at_ms` as a person with `rhythm` lives it. `machine_fallback` uses this machine's zone when
/// the rhythm has none (for the owner); otherwise an unknown zone gives `None`.
pub fn clock(at_ms: u64, rhythm: &Rhythm, machine_fallback: bool) -> Option<PersonClock> {
    let (tz, zone) = match rhythm.time_zone.as_deref().map(TimeZone::get) {
        Some(Ok(tz)) => (tz, rhythm.time_zone.clone().unwrap_or_default()),
        _ if machine_fallback => {
            let tz = TimeZone::system();
            let name = tz
                .iana_name()
                .map_or_else(|| "this machine's zone".to_string(), str::to_string);
            (tz, name)
        }
        _ => return None,
    };
    let ts = Timestamp::from_millisecond(i64::try_from(at_ms).ok()?).ok()?;
    let local = ts.to_zoned_datetime(tz);
    let hour = u8::try_from(local.hour()).ok()?;
    let h12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    Some(PersonClock {
        when: format!(
            "{} {}:{:02}{}",
            local.strftime("%a %-d %b"),
            h12,
            local.minute(),
            if hour < 12 { "am" } else { "pm" }
        ),
        part: part_of_day(hour),
        zone,
    })
}

impl crate::Daemon {
    pub(crate) fn clock_lines(
        &self,
        friend_id: Option<&str>,
        now_ms: u64,
        opening: Option<&crate::TurnRequest>,
    ) -> Vec<String> {
        clock_lines(
            self.bundle().root(),
            &self.redactor,
            opening.and_then(|_| self.state.get().map(|s| s.arc.as_ref())),
            friend_id,
            opening,
            now_ms,
        )
    }

    /// The reading `req`'s turn opens with.
    pub(crate) fn turn_clock(&self, req: &crate::TurnRequest, shown_ms: u64) -> TurnClock {
        TurnClock {
            shown_ms,
            friend_id: req.friend_id.clone(),
            approval_id: None,
        }
    }

    pub(crate) fn news_clock(&self, step: &mut NewsStep, from_peer: bool) -> Option<String> {
        news_clock(
            self.bundle().root(),
            &self.redactor,
            self.clock.as_ref(),
            step,
            from_peer,
        )
    }
}

fn clock_lines(
    bundle_root: &Path,
    redactor: &SecretRedactor,
    arc: Option<&ArcStore>,
    friend_id: Option<&str>,
    opening: Option<&crate::TurnRequest>,
    now_ms: u64,
) -> Vec<String> {
    let friend_id = friend_id.map(str::trim).filter(|s| !s.is_empty());
    let sender = sender_lines(arc, bundle_root, friend_id, opening, now_ms);
    std::iter::once(format!("time_utc: {}", crate::format_utc_iso8601(now_ms)))
        .chain(
            sender
                .into_iter()
                .map(|line| redactor.redact(&neutralize_turn_context_tags(&line))),
        )
        .collect()
}

/// The time now, for a running turn, sub-agent or habit, when this step brings a message, another
/// session's news or a tool result after a long wait. Several on one step share one reading.
pub(crate) fn news_clock(
    bundle_root: &Path,
    redactor: &SecretRedactor,
    clock: &dyn Clock,
    step: &mut NewsStep,
    from_peer: bool,
) -> Option<String> {
    // 1 hour: arimendelow 2026-12-25, keep short turns quiet; documented in #3741.
    const HOUR_MS: u64 = 60 * 60 * 1000;
    let last = step.clock.as_mut()?;
    let now = clock.now_ms();
    let overdue = step.tool_result && now.saturating_sub(last.shown_ms) > HOUR_MS;
    if !step.guided && !from_peer && !overdue {
        return None;
    }
    last.shown_ms = now;
    let friend_id = last.friend_id.as_deref();
    let lines = clock_lines(bundle_root, redactor, None, friend_id, None, now);
    Some(format!(
        "{}\n{}",
        ouro_mind::now::NEWS_PREFIX,
        lines.join("\n")
    ))
}

/// The turn context's lines about the sender's time: their local time and part of day,
/// how long since they last wrote, and how many messages they were sent since. A turn with no
/// sender (a habit, the owner's terminal) is told the owner's time, and what has piled up for them.
fn sender_lines(
    arc: Option<&ArcStore>,
    bundle_root: &Path,
    friend_id: Option<&str>,
    opening: Option<&crate::TurnRequest>,
    now_ms: u64,
) -> Vec<String> {
    let friends = BundleFriends::new(bundle_root);
    let owner = friends.owner();
    let sender = friend_id.and_then(|id| friends.records().into_iter().find(|f| f.id == id));
    let (person, is_owner) = match (&sender, &owner) {
        (Some(s), Some(o)) => (Some(s), s.id == o.id),
        (Some(s), None) => (Some(s), false),
        (None, o) => (o.as_ref(), true),
    };
    let name = person.map_or_else(|| "your owner".to_string(), |p| p.name.clone());
    let whose = format!("{name}'s");
    let rhythm = person
        .map(|p| rhythm(bundle_root, &p.id))
        .unwrap_or_default();
    let mut lines = vec![match clock(now_ms, &rhythm, is_owner) {
        Some(c) => format!("local_time: {}", c.line(&whose)),
        None => {
            let mine = clock(now_ms, &Rhythm::default(), true)
                .map(|c| format!("; it's {}", c.line("your owner's")))
                .unwrap_or_default();
            format!(
                "local_time: {whose} time zone isn't known yet (set it with set_time_zone once \
                 their messages show it){mine}"
            )
        }
    }];
    // Others read a group, so it isn't told how much somebody there was sent alone.
    let alone = opening.is_some_and(|req| req.group.is_none());
    // A job or habit may be about to write to the owner. Somebody unknown has no friend id either.
    let own_work = alone
        && friend_id.is_none()
        && opening.is_some_and(|req| req.trust == Trust::Family && req.sender_name.is_none());
    let about = sender.as_ref().or(owner.as_ref().filter(|_| own_work));
    let before = opening.and_then(|req| req.inbound_key.as_deref());
    if let (Some(arc), Some(p)) = (arc, about)
        && let Ok(Some(at)) = last_wrote(arc, p, before)
    {
        let sent = opening.filter(|_| alone).map_or(0, |req| {
            let shown = Shown::to(arc, bundle_root, &req.session, friend_id, None, now_ms);
            sent_since(arc, &friends, p, &shown, at).unwrap_or(0)
        });
        if sender.is_some() || sent > 1 {
            let sent = (sent > 0).then(|| format!("; {sent} sent since"));
            lines.push(format!(
                "previous_message: {name} last wrote {}{}",
                ago(now_ms.saturating_sub(at)),
                sent.unwrap_or_default()
            ));
        }
    }
    lines
}

/// How many messages `person` was sent after `at_ms`, by any session, in chats with them alone,
/// as far as `shown` lets the reader know of them. Sends from the agent's other machines count when
/// they went through this one, as they do in a chat that lives here.
pub(crate) fn sent_since(
    arc: &ArcStore,
    friends: &BundleFriends,
    person: &FriendRecord,
    shown: &Shown,
    at_ms: u64,
) -> ouro_arc::Result<usize> {
    let sent = arc.sent_after(at_ms)?;
    // Every lookup in the bundle reads all its records again.
    let friends = StaticFriends(friends.records());
    let mut theirs = HashMap::new();
    let mut count = 0;
    for (session, key) in &sent {
        let theirs = match theirs.get(session.as_str()) {
            Some(theirs) => *theirs,
            None => {
                let with = alone_with(arc, &friends, session)?;
                let is_them = with.is_some_and(|f| f.id == person.id);
                theirs.insert(session.as_str(), is_them);
                is_them
            }
        };
        count += usize::from(theirs && shown.sent(arc, session, key));
    }
    Ok(count)
}

/// Whose chat `session` is, when it is with one person who is written to there.
fn alone_with(
    arc: &ArcStore,
    friends: &StaticFriends,
    session: &str,
) -> ouro_arc::Result<Option<FriendRecord>> {
    let Some((transport, conv)) = session.split_once(':') else {
        return Ok(None);
    };
    // What is said in a call is heard as it is said, and an agent speaks for people over MCP.
    if transport.starts_with("voice") || transport == "mcp" {
        return Ok(None);
    }
    Ok(match arc.chat_identity(transport, conv)? {
        (None, Some(ext), tenant) => friends.lookup_in_tenant(transport, &ext, tenant.as_deref()),
        // They may never have written there. Then the chat is named after them.
        (None, None, _) => plain(session)
            .split_once(':')
            .and_then(|(transport, address)| friends.lookup(transport, address)),
        _ => None,
    })
}

/// When `person` last wrote, in any chat, before `before_key`.
pub(crate) fn last_wrote(
    arc: &ArcStore,
    person: &FriendRecord,
    before_key: Option<&str>,
) -> ouro_arc::Result<Option<u64>> {
    let last = Cell::new(None);
    // One sent before can arrive after, so the newest to arrive isn't always the last they sent.
    newest_from(arc, person, before_key, |arrived, sent, _| {
        last.set(last.get().max(Some(sent)));
        (Some(arrived) <= last.get()).then_some(())
    })?;
    Ok(last.get())
}

/// The first message `person` sent after `after_ms`, in any chat, as journaled.
pub(crate) fn first_since(
    arc: &ArcStore,
    person: &FriendRecord,
    after_ms: u64,
) -> ouro_arc::Result<Option<(u64, Value)>> {
    let first = RefCell::new(None);
    // One sent before can arrive after, so it is passed over, not the end.
    newest_from(arc, person, None, |arrived, sent, payload| {
        if sent > after_ms && first.borrow().as_ref().is_none_or(|(at, _)| sent <= *at) {
            first.replace(Some((sent, payload.clone())));
        }
        (arrived <= after_ms).then_some(())
    })?;
    Ok(first.into_inner())
}

/// What `found` makes of the newest message from `person` that it makes anything of, given when it
/// arrived and when they sent it, which can be long before. Another agent speaking for them over
/// MCP isn't them.
fn newest_from<T>(
    arc: &ArcStore,
    person: &FriendRecord,
    before_key: Option<&str>,
    found: impl Fn(u64, u64, &Value) -> Option<T>,
) -> ouro_arc::Result<Option<T>> {
    arc.find_message(
        &person.id,
        before_key,
        |transport, sender, tenant| {
            let mut ids = person.external_ids.iter();
            ids.any(|e| e.matches(transport, sender, tenant))
        },
        |at, payload| {
            if payload["transport"] == "mcp" {
                return None;
            }
            let sent = payload["params"]["sent_at"].as_u64();
            found(at, sent.map_or(at, |sent| sent.min(at)), payload)
        },
    )
}

/// `3h ago`, `12m ago`, `2d ago`.
pub fn ago(ms: u64) -> String {
    let m = ms / 60_000;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m}m ago"),
        60..=2879 => format!("{}h ago", m / 60),
        _ => format!("{}d ago", m / 1440),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {

    #[test]
    fn a_name_two_friends_share_gives_no_zone_and_an_id_still_does() {
        let root = tempfile::tempdir().unwrap();
        let rhythms = root.path().join("friends/_rhythms");
        std::fs::create_dir_all(&rhythms).unwrap();
        for (id, zone) in [
            ("sam-la", "America/Los_Angeles"),
            ("sam-uk", "Europe/London"),
        ] {
            let friend = serde_json::json!({"id": id, "name": "Sam", "trustLevel": "friend"});
            let path = root.path().join(format!("friends/{id}.json"));
            std::fs::write(path, friend.to_string()).unwrap();
            let zone = serde_json::json!({"timeZone": zone}).to_string();
            std::fs::write(rhythms.join(format!("{id}.json")), zone).unwrap();
        }
        assert!(zone_named(Some(root.path()), "Sam").is_err());
        let (zone, _) = zone_named(Some(root.path()), "sam-uk").unwrap();
        assert_eq!(zone.iana_name(), Some("Europe/London"));
    }

    #[test]
    fn local_times_read_as_people_write_them() {
        let la = TimeZone::get("America/Los_Angeles").unwrap();
        let ms = |iso: &str| ouro_arc::parse_iso8601_utc_ms(iso).unwrap();
        // 20:00Z on 7 March is noon in Los Angeles; the next morning is after the jump to PDT.
        let now = ms("2026-03-07T20:00:00Z");
        assert_eq!(
            local_time_ms(&la, "run_at", "9am", now),
            Ok(ms("2026-03-08T16:00:00Z"))
        );
        assert_eq!(
            local_time_ms(&la, "run_at", "12:30pm", now),
            Ok(ms("2026-03-07T20:30:00Z"))
        );
        assert_eq!(
            local_time_ms(&la, "run_at", "12am", now),
            Ok(ms("2026-03-08T08:00:00Z"))
        );
        assert_eq!(
            local_time_ms(&la, "run_at", "18:45", now),
            Ok(ms("2026-03-08T02:45:00Z"))
        );
        assert_eq!(
            local_time_ms(&la, "run_at", "2026-07-01T09:00", now),
            Ok(ms("2026-07-01T16:00:00Z"))
        );
        for bad in ["9", "13pm", "25:00", "soon"] {
            assert!(local_time_ms(&la, "run_at", bad, now).is_err(), "{bad}");
        }
        for zoned in [
            "2026-07-01T09:00:00-05",
            "2026-07-01T09:00[America/New_York]",
        ] {
            let err = local_time_ms(&la, "run_at", zoned, now).unwrap_err();
            assert!(err.contains("names its own zone"), "{err}");
        }
        assert_eq!(
            local_label(&la, ms("2026-07-01T16:00:00Z"), "Sam's time"),
            "Wed 1 Jul 9:00am (Sam's time)"
        );
    }

    use super::*;

    const DEC20_0730Z: u64 = 1_797_751_800_000; // 2026-12-20T07:30:00Z

    #[test]
    fn a_person_in_los_angeles_sees_their_own_night() {
        let r = Rhythm {
            time_zone: Some("America/Los_Angeles".into()),
        };
        let c = clock(DEC20_0730Z, &r, false).unwrap();
        assert_eq!(c.when, "Sat 19 Dec 11:30pm");
        assert_eq!(
            c.line("Pat's"),
            "Sat 19 Dec 11:30pm, night (America/Los_Angeles, Pat's time)"
        );
        // Summer time moves the clock.
        let july = 1_783_582_200_000; // 2026-07-09T07:30:00Z
        assert_eq!(clock(july, &r, false).unwrap().when, "Thu 9 Jul 12:30am");
    }

    #[test]
    fn unknown_zones_are_not_guessed_except_the_owners() {
        assert_eq!(clock(DEC20_0730Z, &Rhythm::default(), false), None);
        assert!(clock(DEC20_0730Z, &Rhythm::default(), true).is_some());
        assert_eq!(
            [3, 9, 14, 19].map(part_of_day),
            ["night", "morning", "afternoon", "evening"]
        );
        assert_eq!(ago(3 * 3_600_000 + 5), "3h ago");
    }

    #[test]
    fn reads_the_rhythm_file_and_ignores_what_is_unsafe_or_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let rhythms = dir.path().join("friends/_rhythms");
        std::fs::create_dir_all(&rhythms).unwrap();
        std::fs::write(
            rhythms.join("friend-pat.json"),
            r#"{"timeZone":"Europe/London","quietHours":{"start":23,"end":6}}"#,
        )
        .unwrap();
        std::fs::write(
            rhythms.join("friend-x.json"),
            r#"{"timeZone":"Mars/Olympus","quietHours":{"start":5,"end":5}}"#,
        )
        .unwrap();
        assert_eq!(
            rhythm(dir.path(), "friend-pat"),
            Rhythm {
                time_zone: Some("Europe/London".into()),
            }
        );
        assert_eq!(rhythm(dir.path(), "friend-x"), Rhythm::default());
        assert_eq!(rhythm(dir.path(), "../friend-pat"), Rhythm::default());
        assert_eq!(rhythm(dir.path(), "nobody"), Rhythm::default());

        // Hours an older build stored are dropped; everything else in the file stays.
        std::fs::write(
            rhythms.join("friend-y.json"),
            r#"{"timeZone":"Asia/Tokyo"}"#,
        )
        .unwrap();
        std::fs::write(rhythms.join("broken.json"), "{").unwrap();
        std::fs::write(rhythms.join("notes.txt"), "quietHours").unwrap();
        // One entry that can't be read doesn't stop the rest.
        std::fs::create_dir(rhythms.join("a-folder.json")).unwrap();
        let mut errors = Vec::new();
        assert_eq!(drop_quiet_hours(dir.path(), &mut errors), 2);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("a-folder.json"), "{errors:?}");
        std::fs::remove_dir(rhythms.join("a-folder.json")).unwrap();
        errors.clear();
        assert_eq!(drop_quiet_hours(dir.path(), &mut errors), 0);
        let kept: Value =
            serde_json::from_slice(&std::fs::read(rhythms.join("friend-pat.json")).unwrap())
                .unwrap();
        assert_eq!(kept, serde_json::json!({"timeZone": "Europe/London"}));
        assert_eq!(drop_quiet_hours(&dir.path().join("none"), &mut errors), 0);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
