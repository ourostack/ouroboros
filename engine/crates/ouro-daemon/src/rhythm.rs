//! Friends owns the rhythm files. The journal, unlike `lastSeenAt`, distinguishes a previous
//! message from the one we're answering, a reaction, and an arrival queued behind this turn.

use jiff::{Timestamp, Zoned, tz::TimeZone};
use ouro_arc::ArcStore;
use ouro_mind::{QuietHours, now::ago, prompt::neutralize_turn_context_tags};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord, owner_of};
use serde_json::Value;
use std::path::Path;

pub(crate) struct Rhythm {
    pub zone: Option<TimeZone>,
    hours: Option<(i8, i8)>,
    owner_default: Option<QuietHours>,
}

fn read(root: &Path, id: &str) -> Option<Value> {
    if id.is_empty() || id.contains(['/', '\\', ':']) || matches!(id, "." | "..") {
        return None;
    }
    let dir = root.join("friends").join("_rhythms");
    let path = dir.join(format!("{id}.json"));
    if dir.is_symlink() || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn hours(value: &Value) -> Option<(i8, i8)> {
    let hour = |key: &str| value[key].as_u64().filter(|&h| h < 24).map(|h| h as i8);
    let (start, end) = (hour("start")?, hour("end")?);
    (start != end).then_some((start, end))
}

impl Rhythm {
    pub fn load(root: &Path, id: &str, owner: bool, default: Option<QuietHours>) -> Self {
        let data = read(root, id).unwrap_or_default();
        let zone = data["timeZone"]
            .as_str()
            .and_then(|name| TimeZone::get(name).ok())
            .filter(|zone| !zone.is_unknown())
            .or_else(|| owner.then(TimeZone::system));
        Self {
            zone,
            hours: hours(&data["quietHours"]),
            owner_default: default.filter(|_| owner),
        }
    }

    fn local(&self, ms: u64) -> Option<Zoned> {
        Some(
            Timestamp::from_millisecond(ms.try_into().ok()?)
                .ok()?
                .to_zoned(self.zone.clone()?),
        )
    }

    fn quiet_end(&self, now: u64) -> Option<u64> {
        let Some((start, end)) = self.hours else {
            return self.owner_default?.end_after(now);
        };
        let time = self.local(now)?;
        let day = if start > end && time.hour() >= start {
            time.date().tomorrow().ok()?
        } else if time.hour() < end && (start > end || time.hour() >= start) {
            time.date()
        } else {
            return None;
        };
        let end = time.time_zone().to_timestamp(day.at(end, 0, 0, 0)).ok()?;
        end.as_millisecond().try_into().ok()
    }

    fn quiet_until(&self, now: u64) -> Option<String> {
        let end = self.local(self.quiet_end(now)?)?;
        let format = if end.minute() == 0 {
            "%-I%P"
        } else {
            "%-I:%M%P"
        };
        Some(end.strftime(format).to_string())
    }
}

pub(crate) struct Clocks<'a> {
    pub root: &'a Path,
    pub arc: Option<&'a ArcStore>,
    pub now: u64,
    pub before_key: Option<&'a str>,
    pub default: Option<QuietHours>,
}

impl Clocks<'_> {
    pub fn sender(&self, id: &str, sender_name: Option<&str>) -> String {
        let records = BundleFriends::new(self.root).records();
        let friend = records.iter().find(|f| f.id == id);
        let name = sender_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| friend.map(|f| f.name.as_str()))
            .unwrap_or(id);
        let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
        let owner = owner_of(records.iter().cloned()).is_some_and(|f| f.id == id);
        let rhythm = Rhythm::load(self.root, id, owner, self.default);
        let mut text = match rhythm.local(self.now) {
            Some(local) => format!(
                "local_time: {}, {} ({}, {name}'s time)",
                local.strftime("%a %-d %b %-I:%M%P"),
                day_part(local.hour()),
                local.time_zone().iana_name().unwrap_or("machine time"),
            ),
            None => format!("local_time: unknown ({name}'s time)"),
        };
        if let Some(end) = rhythm.quiet_until(self.now) {
            text.push_str(&format!("\nit's {name}'s quiet hours until {end}"));
        }
        if let Some(age) = self.elapsed(id, friend) {
            text.push_str(&format!(
                "\nBefore this message, {name} last wrote {age} ago"
            ));
        }
        neutralize_turn_context_tags(&text).into_owned()
    }

    pub fn board_line(&self, friend: &FriendRecord, owner: bool) -> String {
        let rhythm = Rhythm::load(self.root, &friend.id, owner, self.default);
        let time = match rhythm.local(self.now) {
            Some(local) => format!("{}, {}", local.strftime("%-I:%M%P"), day_part(local.hour())),
            None => "local time unknown".into(),
        };
        let mut text = format!("{}: {time}", friend.name);
        if let Some(end) = rhythm.quiet_until(self.now) {
            text.push_str(&format!(", their quiet hours until {end}"));
        }
        if let Some(age) = self.elapsed(&friend.id, Some(friend)) {
            text.push_str(&format!("; last wrote {age} ago"));
        }
        text
    }

    fn elapsed(&self, id: &str, friend: Option<&FriendRecord>) -> Option<String> {
        let last = self
            .arc?
            .previous_message_ms(id, self.before_key, self.now, |transport, ext, tenant| {
                friend.is_some_and(|f| {
                    f.external_ids
                        .iter()
                        .any(|e| e.matches(transport, ext, tenant))
                })
            })
            .ok()??;
        Some(ago(self.now - last))
    }
}

fn day_part(hour: i8) -> &'static str {
    match hour {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=21 => "evening",
        _ => "night",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_owner_inherits_the_machine_zone_and_legacy_quiet_hours()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let quiet = Some(QuietHours::new(22, 7, -480)?);
        let owner = Rhythm::load(dir.path(), "owner", true, quiet);
        assert_eq!(owner.zone, Some(TimeZone::system()));
        assert_eq!(owner.quiet_end(6 * 3_600_000), Some(15 * 3_600_000));
        assert_eq!(owner.quiet_end(15 * 3_600_000), None);
        let friend = Rhythm::load(dir.path(), "someone", false, quiet);
        assert!(friend.zone.is_none());
        assert_eq!(friend.quiet_end(6 * 3_600_000), None);
        Ok(())
    }

    #[test]
    fn inferred_zones_and_local_boundaries_override_owner_defaults()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("friends/_rhythms");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("pat.json"),
            r#"{"timeZone":"Etc/GMT+8","quietHours":{"start":22,"end":7}}"#,
        )?;
        let pat = Rhythm::load(root.path(), "pat", true, Some(QuietHours::new(8, 18, 0)?));
        assert_eq!(pat.quiet_end(6 * 3_600_000 - 1), None);
        assert_eq!(pat.quiet_end(6 * 3_600_000), Some(15 * 3_600_000));
        assert_eq!(pat.quiet_end(15 * 3_600_000), None);
        std::fs::write(
            dir.join("pat.json"),
            r#"{"timeZone":"not/a/zone","quietHours":{"start":22,"end":7}}"#,
        )?;
        let unknown = Rhythm::load(root.path(), "pat", false, None);
        assert!(unknown.zone.is_none());
        assert_eq!(unknown.quiet_end(6 * 3_600_000), None);
        Ok(())
    }
}
