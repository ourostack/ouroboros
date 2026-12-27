//! One change of running engine, on one admitted turn of this bundle.

use crate::{Daemon, push_line, resume};
use ouro_arc::ArcStore;
use ouro_core::build;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{ContentBlock, Message};
use ouro_mind::now::gist;
use ouro_mind::prompt::{render_turn_context, turn_context_of};
use serde::Deserialize;
use std::fs::{File, TryLockError};
use std::io::{self, BufReader};

pub(super) struct Claim {
    _lock: File,
    build: String,
    before: Option<String>,
}

impl Claim {
    /// Guidance can checkpoint the opening before the first model call. Keep the guidance,
    /// but save the notice only with the first assistant step and its receipt.
    pub(super) fn for_save(
        &self,
        saved: &mut [Message],
        key: &str,
        answered: bool,
    ) -> Option<&str> {
        if answered {
            return Some(&self.build);
        }
        if let Some(opening) = saved.iter_mut().rfind(|m| resume::turn_key(m) == Some(key))
            && turn_context_of(opening).is_some()
        {
            if let Some(before) = &self.before {
                if let ContentBlock::Text { text, .. } = &mut opening.content[0] {
                    text.clone_from(before);
                }
            } else {
                opening.content.remove(0);
            }
        }
        None
    }
}

impl Daemon {
    /// Keep the claim until the first saved assistant step. Other sessions go on without
    /// waiting; dropping the file (including on process exit) releases an uncommitted claim.
    pub(super) fn version_notice(&self, arc: &ArcStore, evidence: &mut String) -> Option<Claim> {
        let build = build::identity();
        let (lock, previous) = match claim(arc, &build) {
            Ok(change) => change?,
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "version_notice_unavailable",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("error", error.to_string()),
                );
                return None;
            }
        };
        let log = match changelog() {
            Ok(log) => log,
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "changelog_unreadable",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("error", error.to_string()),
                );
                None
            }
        };
        let text = notice(&previous, &build, log);
        let before = render_turn_context(evidence);
        push_line(evidence, &self.redactor.redact(&text));
        Some(Claim {
            _lock: lock,
            build,
            before,
        })
    }
}

fn claim(arc: &ArcStore, build: &str) -> io::Result<Option<(File, String)>> {
    let pending = || {
        arc.told_runtime_version()
            .map(|v| v.filter(|v| v != build))
            .map_err(io::Error::other)
    };
    if pending()?.is_none() {
        return Ok(None);
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(arc.path().with_file_name("runtime-version.lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(pending()?.map(|previous| (lock, previous))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// What every build outside a release job calls its version.
const UNRELEASED: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Changelog {
    versions: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    version: String,
    changes: Vec<String>,
}

fn changelog() -> io::Result<Option<Changelog>> {
    // Only the installation's notes, never a file in the caller's working directory.
    let path = std::env::current_exe()?.with_file_name("changelog.json");
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map(Some)
            .map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Stage {
    Alpha(u64),
    Beta(u64),
    Rc(u64),
    Stable,
}

// The engine's short v2-alpha.N tags precede numbered releases. Unordered build
// labels get a neutral "changed" rather than an invented direction.
fn release(tag: &str) -> Option<([u64; 3], Stage)> {
    // The npm harness's 0.1.0-alpha.N line has its own counter, unrelated to v2-alpha.N.
    if tag == UNRELEASED || tag.trim_start_matches('v').starts_with("0.1.0-alpha.") {
        return None;
    }
    let tag = tag
        .strip_prefix("v2-")
        .or_else(|| tag.strip_prefix('v'))
        .unwrap_or(tag);
    let tag = tag.split('+').next()?;
    let (core, pre) = if let Some((core, pre)) = tag.split_once('-') {
        (core, Some(pre))
    } else if tag.starts_with(char::is_alphabetic) {
        ("0.0.0", Some(tag))
    } else {
        (tag, None)
    };
    let mut parts = core.split('.');
    let numbers = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    if parts.next().is_some() {
        return None;
    }
    let stage = match pre {
        None => Stage::Stable,
        Some(pre) => {
            let (kind, n) = pre.split_once('.')?;
            let n = n.parse().ok()?;
            match kind {
                "alpha" => Stage::Alpha(n),
                "beta" => Stage::Beta(n),
                "rc" => Stage::Rc(n),
                _ => return None,
            }
        }
    };
    Some((numbers, stage))
}

fn notice(previous: &str, current: &str, log: Option<Changelog>) -> String {
    let (Some(from), Some(to)) = (release(previous), release(current)) else {
        // Builds from before the notice left only this version, which no release ever had.
        let previous = match previous {
            UNRELEASED => "an earlier source build".into(),
            other => gist(other),
        };
        return format!("Ouroboros changed from {previous} to {current}.");
    };
    if from == to {
        return format!("Ouroboros changed from {previous} to {current}.");
    }
    let back = from > to;
    let verb = if back { "went back" } else { "updated" };
    let mut text = format!("Ouroboros {verb} from {previous} to {current}.");
    let Some(log) = log else { return text };
    let (low, high) = if back { (to, from) } else { (from, to) };
    let mut entries: Vec<_> = log
        .versions
        .into_iter()
        .filter_map(|entry| {
            let version = release(&entry.version)?;
            (low < version && version <= high).then_some((version, entry.changes))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    // #3742 (2026-12-25) asks for a few lines. Two gists plus the versions is our
    // estimate of what fits without crowding out the request.
    for line in entries
        .into_iter()
        .flat_map(|(_, changes)| changes)
        .map(|change| gist(&change))
        .filter(|line| !line.is_empty())
        .take(2)
    {
        let label = if back { "Rolled back: " } else { "- " };
        push_line(&mut text, &format!("{label}{line}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_crossed_by_this_update_are_news_newest_first() {
        let log = || {
            serde_json::from_str(
                r#"{"versions":[
            {"version":"v2-alpha.9","changes":["Already known."]},
            {"version":"v2-alpha.10","changes":["New search tool.","Third item."]},
            {"version":"v2-2.0.1","changes":["Not installed."]},
            {"version":"2.0.0","changes":["", "A lost\nreply is retried."]}
        ]}"#,
            )
            .ok()
        };
        assert_eq!(
            notice("v2-alpha.9", "v2-2.0.0", log()),
            "Ouroboros updated from v2-alpha.9 to v2-2.0.0.\n- A lost reply is retried.\n- New search tool."
        );
        assert_eq!(
            notice("v2-2.0.1", "v2-2.0.0", log()),
            "Ouroboros went back from v2-2.0.1 to v2-2.0.0.\nRolled back: Not installed."
        );
        assert_eq!(
            notice("v2-2.0.9", "v2-2.0.10", log()),
            "Ouroboros updated from v2-2.0.9 to v2-2.0.10."
        );
        assert_eq!(
            notice("v2-dryrun", "v2-alpha.10", log()),
            "Ouroboros changed from v2-dryrun to v2-alpha.10."
        );
        assert_eq!(
            notice("v2-2.0.1", "source build 0123456789ab", log()),
            "Ouroboros changed from v2-2.0.1 to source build 0123456789ab."
        );
        assert_eq!(
            notice(UNRELEASED, "v2-2.0.1", log()),
            "Ouroboros changed from an earlier source build to v2-2.0.1."
        );
        assert_eq!(
            notice("0.1.0-alpha.1814", "v2-alpha.75", log()),
            "Ouroboros changed from 0.1.0-alpha.1814 to v2-alpha.75."
        );
    }
}
