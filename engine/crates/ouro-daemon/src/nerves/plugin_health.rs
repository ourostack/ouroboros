//! Doctor, its saved notices and peer watches must agree about the identity and explanation of a
//! loader failure, including reports from before plugins had keys.

use crate::PLUGIN_CHECK;
use ouro_core::redact::SecretRedactor;
use ouro_hands::plugins::is_kebab_name;
use serde_json::Value;
use std::collections::BTreeMap;

pub struct Finding {
    /// Its plugin is on its way: nothing to fix or wake for, and it hasn't recovered yet.
    pub ok: bool,
    pub problem: String,
    pub says: String,
    pub fix: Option<&'static str>,
    pub unread: bool,
}

// Of two reports on one plugin the first here is said, and a download on its way hides no fault.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fault {
    UnknownName,
    Pin,
    Skill,
    Conflict,
    Fetch,
    Absent,
    Load,
    NotStarted,
    Downloading,
    Arrived,
    InvalidName,
    Lock,
    Unread,
}

pub fn plugin_error(d: &Value) -> bool {
    d["code"] == "plugin_not_loaded" && d["severity"] == "error"
}

/// Recognize the old bundle lines, but leave the separate hooks check alone.
pub fn legacy(message: &str) -> bool {
    if let Some(rest) = message.strip_prefix("plugin `") {
        return !rest
            .split_once('`')
            .is_some_and(|(_, why)| why.starts_with(" is on, but turns run without its hooks:"));
    }
    message.starts_with("plugins.lock.json:")
        || message.starts_with("plugin skills conflict:")
        || message.starts_with("ourostack/desk has no plugin `")
        || invalid_name(message).is_some()
}

/// The other checks in a pre-plugin-line report, if it included the plugin check.
pub fn other_checks(message: &str) -> Option<String> {
    let checks = message.strip_prefix("failing check(s): ")?;
    let names = checks.split(", ");
    names.clone().any(|c| c == PLUGIN_CHECK).then(|| {
        names
            .filter(|c| *c != PLUGIN_CHECK)
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// The name with its opening backtick, so it is never another plugin's name.
fn invalid_name(message: &str) -> Option<&str> {
    message
        .strip_suffix(
            "` can't be a plugin's name: correct it in `plugins` in agent.json, or take it out",
        )
        .filter(|name| name.starts_with('`'))
}

// SkillError::Conflict prints its two sources. Only validated plugin names identify a failure,
// never a name guessed from a path.
fn conflict_sources(message: &str) -> Option<[Option<&str>; 2]> {
    let (_, sources) = message
        .strip_prefix("plugin skills conflict: skill `")?
        .split_once("` is provided by both ")?;
    let (first, second) = sources.split_once(" and ")?;
    fn source(s: &str) -> Option<Option<&str>> {
        match s {
            "Builtin" | "Bundle" => Some(None),
            _ => s
                .strip_prefix("Plugin(\"")?
                .strip_suffix("\")")
                .filter(|name| is_kebab_name(name))
                .map(Some),
        }
    }
    Some([source(first)?, source(second)?])
}

/// The loader's own words on one line, so none of them can pass for a line of doctor's.
fn one_line(reason: &str) -> String {
    const MAX: usize = 300; // Claude 2026-12-27: as long as a server's printed error in doctor; guess, not measured
    let line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = SecretRedactor::new().redact(&line.replace(char::is_control, ""));
    match line.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

impl Fault {
    /// The plugin a loader message is about, what is wrong with it, and the message's own reason
    /// where the fault alone doesn't say it.
    fn read(message: &str) -> (&str, Self, &str) {
        let quoted = |prefix: &str| {
            message
                .strip_prefix(prefix)?
                .split_once('`')
                .filter(|(name, _)| is_kebab_name(name))
        };
        if let Some((name, _)) = quoted("ourostack/desk has no plugin `") {
            return (name, Self::UnknownName, "");
        }
        if let Some((name, why)) = quoted("plugins.lock.json: unpinned plugin `") {
            return (name, Self::Pin, why.trim_start_matches(": "));
        }
        if let Some(why) = message.strip_prefix("plugins.lock.json:") {
            return ("plugins.lock.json", Self::Lock, why);
        }
        if let Some(why) = message.strip_prefix("plugin skills conflict:") {
            return ("", Self::Conflict, why);
        }
        if let Some(name) = invalid_name(message) {
            return (name, Self::InvalidName, "");
        }
        let Some((name, why)) = quoted("plugin `") else {
            return ("", Self::Unread, "");
        };
        let (fault, why) = if let Some(note) = why.strip_prefix(" isn't on this machine yet: ") {
            let cause = note.strip_suffix(". The running agent gets it by itself, and its skills work from the first turn after that").unwrap_or(note);
            if cause == "it is downloading" {
                (Self::Downloading, "")
            } else if cause.starts_with("its download hasn't begun (") {
                (Self::NotStarted, "")
            } else if let Some(why) = cause.strip_prefix("git: `git fetch` failed:") {
                (Self::Fetch, why)
            } else {
                (Self::Absent, cause)
            }
        } else if why.starts_with(" is not on this machine:") {
            // From a machine whose agent still needs a restart to get a plugin.
            (Self::Absent, "")
        } else if why.starts_with(" has arrived:") {
            (Self::Arrived, "")
        } else {
            let why = why.trim_start_matches(": ");
            if why.starts_with("tree digest mismatch:") {
                (Self::Pin, why)
            } else if let Some(skill) = why.strip_prefix("invalid skill ") {
                (Self::Skill, skill)
            } else {
                (Self::Load, why)
            }
        };
        (name, fault, why)
    }

    fn finding(self, name: &str, why: &str, unread: bool) -> Finding {
        let inspect = "check `plugins` in agent.json and the pins in plugins.lock.json, then run `ouro-v2 doctor` again";
        // A plugin named in agent.json is a download of its own; the bundle's are held to a pin. The
        // running agent reads neither again by itself once it has one.
        let reload = if why.contains("desk-v2") {
            "delete that plugin's folder and run `ouro-v2 restart`, which downloads it again; if it fails the same way, take it out of `plugins` in agent.json"
        } else {
            "restore its pinned copy, pin a version that loads or take it out of plugins.lock.json, then run `ouro-v2 restart`"
        };
        let (says, fix) = match self {
            Self::UnknownName => (
                format!("ourostack/desk has no plugin `{name}` at this release"),
                "correct the name in `plugins` in agent.json or remove it",
            ),
            Self::Pin => (
                format!("plugin `{name}` doesn't match a valid pin"),
                "restore the pinned copy or correct its commit and digest in plugins.lock.json, then run `ouro-v2 restart`",
            ),
            Self::Skill => (format!("plugin `{name}` has an invalid skill"), reload),
            Self::Load => (format!("plugin `{name}` couldn't load"), reload),
            Self::Fetch => (
                format!("plugin `{name}` couldn't download: `git fetch` failed"),
                "check Git access to ourostack/desk; the running agent retries automatically",
            ),
            Self::Absent => (
                format!("plugin `{name}` isn't on this machine"),
                if why.is_empty() {
                    "check the name in `plugins` in agent.json, then run `ouro-v2 restart`"
                } else {
                    "fix what stopped the download; the running agent retries automatically"
                },
            ),
            Self::NotStarted => (
                format!("plugin `{name}` is missing and its download hasn't begun"),
                "the agent's next turn starts it, so run `ouro-v2 doctor` again after that; if it says the same, check that ~/.cache/ouroboros/desk-v2 can be written",
            ),
            Self::Downloading => (
                format!("plugin `{name}` is downloading; its skills load on the turn after that"),
                "",
            ),
            Self::Arrived => (
                format!("plugin `{name}` has arrived; its skills load on the next turn"),
                "",
            ),
            Self::InvalidName => (
                format!(
                    "{}` in `plugins` in agent.json isn't a plugin's name",
                    one_line(name)
                ),
                "correct or remove it; use lowercase letters, digits and single hyphens between words",
            ),
            Self::Lock => (
                "the plugin lockfile couldn't load".into(),
                "correct plugins.lock.json, then run `ouro-v2 restart`",
            ),
            Self::Conflict => (
                if name.is_empty() {
                    "plugin skills conflict".into()
                } else {
                    format!("plugin `{name}` has a skill whose name is already taken")
                },
                "take one of the plugins out, or pin a version without that skill, then run `ouro-v2 restart`",
            ),
            Self::Unread => (
                format!("{PLUGIN_CHECK} failed without usable plugin details"),
                inspect,
            ),
        };
        let coming = matches!(self, Self::Downloading | Self::Arrived);
        let why = one_line(why);
        Finding {
            ok: coming,
            says: if why.is_empty() {
                says
            } else {
                format!("{says}: {why}")
            },
            fix: (!coming).then_some(fix),
            problem: if name.is_empty() {
                PLUGIN_CHECK.into()
            } else {
                format!("{PLUGIN_CHECK}:{name}")
            },
            unread: unread || coming,
        }
    }
}

/// Older doctors only sent plugin_diagnostics. A newer one also reports each failure
/// in diagnostics; neither list need be complete when reading another machine's report.
pub(crate) fn messages(data: &Value, failed: bool) -> impl Iterator<Item = &Value> {
    let errors = data["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| plugin_error(d))
        .map(|d| &d["message"]);
    data["plugin_diagnostics"]
        .as_array()
        .filter(|_| failed)
        .into_iter()
        .flatten()
        .chain(errors)
}

pub fn findings<'a>(
    data: &'a Value,
    failed: bool,
    legacy: impl IntoIterator<Item = &'a str>,
) -> Vec<Finding> {
    let mut faults = BTreeMap::new();
    let mut incomplete = false;
    let mut add = |name: &'a str, fault: (Fault, &'a str)| {
        let kept = faults.entry(name).or_insert(fault);
        *kept = std::cmp::min(*kept, fault);
    };
    for message in messages(data, failed)
        .map(|v| v.as_str().unwrap_or_default())
        .chain(legacy)
    {
        // Lockfile::load rejects the entire file before checking even one installed tree.
        incomplete |= message.starts_with("plugins.lock.json:");
        if let Some(sources) = conflict_sources(message)
            && sources.iter().any(Option::is_some)
        {
            // The registry stops at the first conflict, so another may be behind it.
            incomplete = true;
            for name in sources.into_iter().flatten() {
                let why = message.trim_start_matches("plugin skills conflict: ");
                add(name, (Fault::Conflict, why));
            }
            continue;
        }
        let (name, fault, why) = Fault::read(message);
        // A conflict without usable sources says nothing about which plugins recovered.
        incomplete |= name.is_empty();
        if fault != Fault::Unread {
            add(name, (fault, why));
        }
    }
    let mut found: Vec<Finding> = faults
        .into_iter()
        .map(|(name, (fault, why))| fault.finding(name, why, incomplete))
        .collect();
    // A plugin on its way doesn't account for a failure nobody could read.
    if found.is_empty() && failed || incomplete && found.iter().all(|f| f.ok) {
        found.push(Fault::Unread.finding("", "", true));
    }
    found
}
