//! People's local time, so the agent never works out someone's clock from UTC in its head: the
//! time in their zone, the part of their day, whether it is their quiet hours, and how long since
//! they last wrote.
//!
//! A person's zone and quiet hours come from their rhythm, `friends/_rhythms/<friend id>.json`,
//! which the friends layer keeps as it observes them (`timeZone` in IANA form, `quietHours`
//! `{start, end}` in local hours, start inclusive, end exclusive). The owner's zone falls back to
//! this machine's, which is theirs; anyone else's is shown as not known rather than guessed.

use jiff::Timestamp;
use jiff::tz::TimeZone;
use ouro_arc::ArcStore;
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde_json::Value;
use std::path::Path;

/// A person's rhythm as the friends layer records it. Empty when there is no file yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rhythm {
    pub time_zone: Option<String>,
    /// Local hours, `start` inclusive and `end` exclusive; wraps midnight when `start > end`.
    pub quiet_hours: Option<(u8, u8)>,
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
    let hour = |v: &Value| v.as_u64().filter(|h| *h < 24).map(|h| h as u8);
    Rhythm {
        time_zone: v["timeZone"]
            .as_str()
            .filter(|z| TimeZone::get(z).is_ok())
            .map(str::to_string),
        quiet_hours: match (
            hour(&v["quietHours"]["start"]),
            hour(&v["quietHours"]["end"]),
        ) {
            (Some(s), Some(e)) if s != e => Some((s, e)),
            _ => None,
        },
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
/// `time_zone` and, when given, their quiet hours. `source` is `agent` (the agent's own judgement,
/// written as inferred), `person` (they said so) or `sense` (their device reported it), both
/// written as stated. The agent's judgement never replaces what the person or a sense stated.
/// Every other field in the file is kept, and the file is replaced whole, never half-written.
pub(crate) fn set_zone(
    bundle_root: &Path,
    friend_id: &str,
    name: &str,
    time_zone: &str,
    source: &str,
    quiet_hours: Option<(u8, u8)>,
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
    let mut kept_quiet = false;
    if let Some((start, end)) = quiet_hours {
        if start > 23 || end > 23 || start == end {
            return Err(
                "`quiet_hours` are two different local hours from 0 to 23, like \
                        {\"start\": 22, \"end\": 7}"
                    .into(),
            );
        }
        if basis == "inferred" && file["quietHoursBasis"] == "stated" {
            kept_quiet = true;
        } else {
            file["quietHours"] = serde_json::json!({"start": start, "end": end});
            file["quietHoursBasis"] = basis.into();
            file["quietHoursSource"] = source.into();
        }
    }
    let ts = Timestamp::from_millisecond(i64::try_from(now_ms).unwrap_or(0)).unwrap_or_default();
    file["updatedAt"] = ts.to_string().into();
    let dir = path.parent().ok_or("no rhythm folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{friend_id}.{}.{now_ms}.tmp", std::process::id()));
    std::fs::write(&tmp, format!("{file:#}\n")).map_err(|e| format!("cannot write: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("cannot replace the rhythm file: {e}"))?;
    let r = rhythm(bundle_root, friend_id);
    let mut out = serde_json::json!({
        "friend": name,
        "time_zone": file["timeZone"],
        "basis": file["timeZoneBasis"],
        "quiet_hours": file.get("quietHours"),
        "their_time_now": clock(now_ms, &r, false).map(|c| c.line(&format!("{name}'s"))),
    });
    if kept_quiet {
        out["note"] = format!(
            "{name} stated their quiet hours, so those stay; pass `source: \"person\"` if they \
             told you new ones"
        )
        .into();
    }
    Ok(out)
}

/// Whose quiet hours hold a task: a person's own, in their zone (daylight saving and all), or
/// the owner's `scheduler.quietHours` from agent.json, at its fixed offset.
#[derive(Debug, Clone)]
pub(crate) enum Quiet {
    Fixed(ouro_mind::QuietHours),
    Zoned { tz: TimeZone, hours: (u8, u8) },
}

impl Quiet {
    /// A person's quiet hours from their rhythm; the owner's zone falls back to this machine's.
    pub(crate) fn of(rhythm: &Rhythm, is_owner: bool) -> Option<Self> {
        let hours = rhythm.quiet_hours?;
        let tz = match rhythm.time_zone.as_deref().map(TimeZone::get) {
            Some(Ok(tz)) => tz,
            _ if is_owner => TimeZone::system(),
            _ => return None,
        };
        Some(Self::Zoned { tz, hours })
    }

    /// When the quiet hours `at_ms` falls in end, and whether that is the same local day.
    pub(crate) fn end_after(&self, at_ms: u64) -> Option<(u64, bool)> {
        match self {
            Self::Fixed(q) => {
                let end = q.end_after(at_ms)?;
                Some((end, q.local_day(end) == q.local_day(at_ms)))
            }
            Self::Zoned { tz, hours } => {
                let now = Timestamp::from_millisecond(i64::try_from(at_ms).ok()?)
                    .ok()?
                    .to_zoned_datetime(tz.clone());
                let hour = u8::try_from(now.hour()).ok()?;
                if !in_quiet_hours(hour, *hours) {
                    return None;
                }
                let today = now.date();
                let day = if hour >= hours.1 {
                    today.tomorrow().ok()?
                } else {
                    today
                };
                let end = tz
                    .to_zoned_datetime(day.at(i8::try_from(hours.1).ok()?, 0, 0, 0))
                    .ok()?;
                let ms = u64::try_from(end.timestamp().as_millisecond()).ok()?;
                Some((ms, end.date() == today))
            }
        }
    }
}

/// Whose quiet hours a scheduled task keeps: the person its 1:1 chat reaches, if their rhythm
/// has quiet hours; otherwise the owner's `scheduler.quietHours`, then the owner's rhythm.
pub(crate) struct QuietOf<'a> {
    arc: &'a ArcStore,
    friends: BundleFriends,
    root: &'a Path,
    owner: Option<Quiet>,
    owner_record: Option<FriendRecord>,
    /// When each person came back after a quiet spell lately, read once per person.
    returns: std::cell::RefCell<std::collections::HashMap<String, Vec<u64>>>,
}

/// How long someone has been silent when a message from them shows they are back (awake, or
/// back from away) rather than still talking.
pub(crate) const AWAY_MS: u64 = 3 * 60 * 60 * 1000;
/// How long after someone comes back a task held for them may be due and still go out then:
/// about a night.
pub(crate) const NIGHT_MS: u64 = 12 * 60 * 60 * 1000;

impl<'a> QuietOf<'a> {
    pub(crate) fn new(
        arc: &'a ArcStore,
        root: &'a Path,
        configured: Option<ouro_mind::QuietHours>,
    ) -> Self {
        let friends = BundleFriends::new(root);
        let owner_record = friends.owner();
        // The owner's own setting in agent.json wins over a rhythm the agent may have inferred.
        let owner = configured.map(Quiet::Fixed).or_else(|| {
            owner_record
                .as_ref()
                .and_then(|o| Quiet::of(&rhythm(root, &o.id), true))
        });
        Self {
            arc,
            friends,
            root,
            owner,
            owner_record,
            returns: Default::default(),
        }
    }

    pub(crate) fn of(&self, task: &ouro_arc::ScheduledTask) -> Option<Quiet> {
        self.target(task)
            .and_then(|p| Quiet::of(&rhythm(self.root, &p.id), false))
            .or_else(|| self.owner.clone())
    }

    /// The person the 1:1 chat `task` reports to reaches.
    fn target(&self, task: &ouro_arc::ScheduledTask) -> Option<FriendRecord> {
        let (sense, conv) = task
            .target_sense
            .as_deref()
            .zip(task.target_conversation_id.as_deref())?;
        match self.arc.chat_identity(sense, conv).ok()? {
            (None, Some(ext)) => self.friends.lookup(sense, &ext),
            _ => None,
        }
    }

    /// Whether `task` is still waiting for its first run, so it can be shown as held or brought
    /// forward: one-shot, live and not yet run. A reminder retrying keeps its backoff.
    pub(crate) fn may_hold(task: &ouro_arc::ScheduledTask) -> bool {
        Self::live_one_shot(task) && task.last_run_ms.is_none()
    }

    fn live_one_shot(task: &ouro_arc::ScheduledTask) -> bool {
        task.one_shot && task.enabled && task.status == "active"
    }

    /// Who a live one-shot task that `waits` (urgency `today` or `batch`) is held for:
    /// the person its 1:1 chat reaches, or the owner when it names no chat, when it is due
    /// within the next [`NIGHT_MS`]. Also whether it goes out now: they came back (wrote after
    /// [`AWAY_MS`] of silence) after it was made, and it is due within [`NIGHT_MS`] of that.
    /// `None` when it isn't held for anyone.
    pub(crate) fn held_for(
        &self,
        task: &ouro_arc::ScheduledTask,
        waits: bool,
        now_ms: u64,
    ) -> Option<(FriendRecord, bool)> {
        if !Self::live_one_shot(task) || !waits {
            return None;
        }
        let person = match task.target_sense {
            Some(_) => self.target(task)?,
            None => self.owner_record.clone()?,
        };
        let (made, next) = (task.created_at_ms?, task.next_run_ms?);
        if next > now_ms.saturating_add(NIGHT_MS) {
            return None;
        }
        let mut returns = self.returns.borrow_mut();
        let back = returns
            .entry(person.id.clone())
            .or_insert_with(|| self.came_back(&person, now_ms));
        let up = back
            .iter()
            .any(|at| *at > made && next <= at.saturating_add(NIGHT_MS));
        Some((person, up))
    }

    /// When `person` wrote after [`AWAY_MS`] of silence, in the window a held task could still
    /// be waiting on: the last [`NIGHT_MS`].
    fn came_back(&self, person: &FriendRecord, now_ms: u64) -> Vec<u64> {
        let since = now_ms.saturating_sub(NIGHT_MS + AWAY_MS);
        let mut times = self
            .arc
            .messages_since(&person.id, since, |transport, sender, tenant| {
                person
                    .external_ids
                    .iter()
                    .any(|e| e.matches(transport, sender, tenant))
            })
            .unwrap_or_default();
        times.push(since);
        times.sort_unstable();
        times
            .windows(2)
            .filter(|w| w[1] - w[0] >= AWAY_MS)
            .map(|w| w[1])
            .collect()
    }
}

/// The zone `name` means: an IANA zone, or a friend (id or name) whose zone is known, so the
/// agent can say "9am in Sam's time". Returns the zone and whose time it is.
pub(crate) fn zone_named(root: Option<&Path>, name: &str) -> Result<(TimeZone, String), String> {
    if let Ok(tz) = TimeZone::get(name) {
        return Ok((tz, name.to_string()));
    }
    let friend = root.and_then(|root| {
        BundleFriends::new(root)
            .records()
            .into_iter()
            .find(|f| f.id == name || f.name.eq_ignore_ascii_case(name))
    });
    let Some(friend) = friend else {
        return Err(format!(
            "`{name}` is neither an IANA time zone (like `America/Los_Angeles`) nor a friend's id \
             or name"
        ));
    };
    let zone = root
        .map(|root| rhythm(root, &friend.id))
        .and_then(|r| r.time_zone);
    let tz = zone
        .as_deref()
        .and_then(|z| TimeZone::get(z).ok())
        .ok_or_else(|| {
            format!(
                "{}'s time zone isn't known yet: set it with set_time_zone, or pass an IANA zone",
                friend.name
            )
        })?;
    Ok((tz, format!("{}'s time", friend.name)))
}

/// A local time in `tz` as UTC milliseconds: `HH:MM` (24-hour) or `9am`/`9:30pm` is its next
/// occurrence after `now_ms`; `YYYY-MM-DDTHH:MM[:SS]` is that wall-clock time. A time skipped
/// by a daylight-saving jump lands just after it.
pub(crate) fn local_run_at(tz: &TimeZone, text: &str, now_ms: u64) -> Result<u64, String> {
    let bad = || {
        format!(
            "`run_at` `{text}` with `time_zone`: give a local time like `09:00`, `9am` or \
             `2026-12-21T09:00`"
        )
    };
    let to_ms = |dt: jiff::civil::DateTime| -> Result<u64, String> {
        let at = tz.to_zoned_datetime(dt).map_err(|e| e.to_string())?;
        u64::try_from(at.timestamp().as_millisecond()).map_err(|e| e.to_string())
    };
    if let Ok(dt) = text.parse::<jiff::civil::DateTime>() {
        return to_ms(dt);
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

/// Whether a local `hour` falls in quiet hours `(start, end)`.
pub fn in_quiet_hours(hour: u8, (start, end): (u8, u8)) -> bool {
    if start < end {
        (start..end).contains(&hour)
    } else {
        hour >= start || hour < end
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
    /// Inside their quiet hours, when they are known.
    pub quiet: Option<bool>,
}

impl PersonClock {
    /// `Sat 20 Dec 11:30pm, night, Pat's quiet hours (America/Los_Angeles, Pat's time)`.
    pub fn line(&self, whose: &str) -> String {
        let quiet = if self.quiet == Some(true) {
            format!(", {whose} quiet hours")
        } else {
            String::new()
        };
        format!(
            "{}, {}{quiet} ({}, {whose} time)",
            self.when, self.part, self.zone
        )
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
        quiet: rhythm.quiet_hours.map(|q| in_quiet_hours(hour, q)),
    })
}

/// The turn context's lines about the sender's time: their local time and part of day (with
/// their quiet hours), and how long since they last wrote. A turn with no sender (a habit, the
/// owner's terminal) is told the owner's time.
pub(crate) fn sender_lines(
    arc: Option<&ArcStore>,
    bundle_root: &Path,
    friend_id: Option<&str>,
    inbound_key: Option<&str>,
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
    if let (Some(arc), Some(p)) = (arc, &sender)
        && let Ok(Some(at)) = last_wrote(arc, p, inbound_key)
    {
        lines.push(format!(
            "previous_message: {name} last wrote {}",
            ago(now_ms.saturating_sub(at))
        ));
    }
    lines
}

/// When `person` last wrote, in any chat, before `before_key`.
pub(crate) fn last_wrote(
    arc: &ArcStore,
    person: &ouro_sense_host::friends::FriendRecord,
    before_key: Option<&str>,
) -> ouro_arc::Result<Option<u64>> {
    arc.previous_message_ms(&person.id, before_key, |transport, sender, tenant| {
        person
            .external_ids
            .iter()
            .any(|e| e.matches(transport, sender, tenant))
    })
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
    fn local_times_read_as_people_write_them() {
        let la = TimeZone::get("America/Los_Angeles").unwrap();
        let ms = |iso: &str| ouro_arc::parse_iso8601_utc_ms(iso).unwrap();
        // 20:00Z on 7 March is noon in Los Angeles; the next morning is after the jump to PDT.
        let now = ms("2026-03-07T20:00:00Z");
        assert_eq!(
            local_run_at(&la, "9am", now),
            Ok(ms("2026-03-08T16:00:00Z"))
        );
        assert_eq!(
            local_run_at(&la, "12:30pm", now),
            Ok(ms("2026-03-07T20:30:00Z"))
        );
        assert_eq!(
            local_run_at(&la, "12am", now),
            Ok(ms("2026-03-08T08:00:00Z"))
        );
        assert_eq!(
            local_run_at(&la, "18:45", now),
            Ok(ms("2026-03-08T02:45:00Z"))
        );
        assert_eq!(
            local_run_at(&la, "2026-07-01T09:00", now),
            Ok(ms("2026-07-01T16:00:00Z"))
        );
        for bad in ["9", "13pm", "25:00", "soon"] {
            assert!(local_run_at(&la, bad, now).is_err(), "{bad}");
        }
        assert_eq!(
            local_label(&la, ms("2026-07-01T16:00:00Z"), "Sam's time"),
            "Wed 1 Jul 9:00am (Sam's time)"
        );
        let quiet = Quiet::Zoned {
            tz: la,
            hours: (22, 7),
        };
        assert_eq!(quiet.end_after(now), None);
        assert_eq!(
            quiet.end_after(ms("2026-03-08T07:00:00Z")),
            Some((ms("2026-03-08T14:00:00Z"), false))
        );
    }

    use super::*;

    const DEC20_0730Z: u64 = 1_797_751_800_000; // 2026-12-20T07:30:00Z

    #[test]
    fn a_person_in_los_angeles_at_night_is_in_their_quiet_hours() {
        let r = Rhythm {
            time_zone: Some("America/Los_Angeles".into()),
            quiet_hours: Some((22, 7)),
        };
        let c = clock(DEC20_0730Z, &r, false).unwrap();
        assert_eq!(c.when, "Sat 19 Dec 11:30pm");
        assert_eq!(
            c.line("Pat's"),
            "Sat 19 Dec 11:30pm, night, Pat's quiet hours (America/Los_Angeles, Pat's time)"
        );
        // Summer time moves the clock, not the hours they keep.
        let july = 1_783_582_200_000; // 2026-07-09T07:30:00Z
        assert_eq!(clock(july, &r, false).unwrap().when, "Thu 9 Jul 12:30am");
    }

    #[test]
    fn unknown_zones_are_not_guessed_except_the_owners() {
        assert_eq!(clock(DEC20_0730Z, &Rhythm::default(), false), None);
        assert!(clock(DEC20_0730Z, &Rhythm::default(), true).is_some());
        assert!(in_quiet_hours(23, (22, 7)) && in_quiet_hours(3, (22, 7)));
        assert!(!in_quiet_hours(7, (22, 7)) && in_quiet_hours(13, (13, 14)));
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
                quiet_hours: Some((23, 6))
            }
        );
        assert_eq!(rhythm(dir.path(), "friend-x"), Rhythm::default());
        assert_eq!(rhythm(dir.path(), "../friend-pat"), Rhythm::default());
        assert_eq!(rhythm(dir.path(), "nobody"), Rhythm::default());
    }
}
