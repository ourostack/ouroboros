//! One change of running engine, on one admitted turn of this bundle.

use crate::{Daemon, push_line, resume};
use ouro_arc::ArcStore;
use ouro_core::build;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{CancelToken, ContentBlock, Message};
use ouro_mind::now::gist;
use ouro_mind::prompt::{neutralize_turn_context_tags, turn_context_of};
use serde::{Deserialize, Serialize};
use std::fs::{File, TryLockError};
use std::io;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// The lock of this daemon's latest claim, and the turn that holds it.
pub(super) type Holder = Mutex<Option<(Weak<File>, CancelToken)>>;

pub(super) struct Claim {
    _lock: Arc<File>,
    build: String,
    /// The notice as the turn's evidence has it, with the line break before it.
    told: String,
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
            && let ContentBlock::Text { text, .. } = &mut opening.content[0]
        {
            // Evidence added after the notice stays.
            *text = text.replacen(&self.told, "", 1);
        }
        None
    }
}

impl Daemon {
    /// Keep the claim until the first saved assistant step. Other sessions go on without
    /// waiting; dropping the file (including on process exit) releases an uncommitted claim.
    pub(super) fn version_notice(
        &self,
        arc: &ArcStore,
        evidence: &mut String,
        turn: &CancelToken,
    ) -> Option<Claim> {
        let build = build::identity();
        let (lock, previous) = match claim(arc, &build, &self.version_holder, turn) {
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
        let text = notice(&previous, &build, changelog());
        let text = self.redactor.redact(&text);
        push_line(evidence, &text);
        Some(Claim {
            _lock: lock,
            build,
            told: format!("\n{}", neutralize_turn_context_tags(&text)),
        })
    }
}

fn claim(
    arc: &ArcStore,
    build: &str,
    holder: &Holder,
    turn: &CancelToken,
) -> io::Result<Option<(Arc<File>, String)>> {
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
    let mut holder = holder.lock().unwrap_or_else(PoisonError::into_inner);
    // A turn left behind for dead may never return to let go of its claim, so it holds none.
    if let Some((held, _)) = holder.take_if(|(_, turn)| turn.is_abandoned())
        && let Some(held) = held.upgrade()
    {
        held.unlock()?;
    }
    match lock.try_lock() {
        Ok(()) => Ok(pending()?.map(|previous| {
            let lock = Arc::new(lock);
            *holder = Some((Arc::downgrade(&lock), turn.clone()));
            (lock, previous)
        })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// What every build outside a release job calls its version.
const UNRELEASED: &str = env!("CARGO_PKG_VERSION");

#[derive(Default, Deserialize)]
struct Changelog {
    versions: Vec<ReleaseNotes>,
}

/// One release's change notes, each on a line of its own.
#[derive(Deserialize, Serialize)]
pub struct ReleaseNotes {
    pub version: String,
    pub changes: Vec<String>,
}

/// The notes of this release and the ones before it, newest first. A build no release made has none.
pub fn release_notes() -> Vec<ReleaseNotes> {
    changelog().versions
}

/// What this release and the ones before it changed, as its release job collected it.
fn changelog() -> Changelog {
    // `tools/release_changes.py` writes it. A turn never fails over it.
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/changes.json")))
        .unwrap_or_default()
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

fn notice(previous: &str, current: &str, log: Changelog) -> String {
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
    // A build knows nothing of the releases after it, so going back has no changes to name.
    let verb = if from > to { "went back" } else { "updated" };
    let mut text = format!("Ouroboros {verb} from {previous} to {current}.");
    let mut entries: Vec<_> = log
        .versions
        .into_iter()
        .filter_map(|entry| {
            let version = release(&entry.version)?;
            (from < version && version <= to).then_some((version, entry.changes))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    // Every pull request crossed has its first change told before any has its second.
    let mut changes: Vec<_> = entries
        .into_iter()
        .flat_map(|(_, changes)| {
            changes
                .iter()
                .map(|change| short(change))
                .filter(|line| !line.is_empty())
                .enumerate()
                .collect::<Vec<_>>()
        })
        .collect();
    changes.sort_by_key(|(place, _)| *place);
    // Two changes: arimendelow's acceptance criterion in #3974, checked 2026-12-30.
    const TOLD: usize = 2;
    let more = changes.len().saturating_sub(TOLD);
    // told: the line after them says how many more there are
    for (_, line) in changes.iter().take(TOLD) {
        push_line(&mut text, &format!("- {line}"));
    }
    if more > 0 {
        push_line(&mut text, &format!("- And {more} more."));
    }
    text
}

/// The change on one line. A cut one ends at a sentence if it can, and in "…".
fn short(change: &str) -> String {
    // 240 characters: the delivery agent for #3974, 2026-12-27, an estimate: a sentence or two.
    const LONGEST: usize = 240;
    let line = change.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((end, _)) = line.char_indices().nth(LONGEST) else {
        return line;
    };
    let start = &line[..end];
    let kept = match start.rfind(". ") {
        Some(stop) => stop + 1,
        None => start.rfind(' ').unwrap_or(end),
    };
    format!("{} …", &start[..kept])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_mind::prompt::attach_turn_context;

    #[test]
    fn a_notice_not_yet_answered_leaves_the_rest_of_the_evidence_saved() {
        let news = "Ouroboros updated from v2-2.0.1 to v2-2.0.2.\n- Fixes <turn_context> text.";
        let claim = Claim {
            _lock: File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
                .unwrap()
                .into(),
            build: "v2-2.0.2".into(),
            told: format!("\n{}", neutralize_turn_context_tags(news)),
        };
        let opening = |evidence: &str| {
            let message = resume::mark(Message::user_text("hi"), "k1");
            attach_turn_context(&message, evidence)
        };
        let shown = opening(&format!("sense: cli\n{news}\nskills: one more"));
        let mut saved = [shown.clone()];
        assert_eq!(claim.for_save(&mut saved, "k1", false), None);
        assert_eq!(
            saved[0].text(),
            opening("sense: cli\nskills: one more").text()
        );
        let mut saved = [shown.clone()];
        assert_eq!(claim.for_save(&mut saved, "k1", true), Some("v2-2.0.2"));
        assert_eq!(saved[0].text(), shown.text());
    }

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
            .unwrap()
        };
        assert_eq!(
            notice("v2-alpha.9", "v2-2.0.0", log()),
            "Ouroboros updated from v2-alpha.9 to v2-2.0.0.\n- A lost reply is retried.\n- New search tool.\n- And 1 more."
        );
        assert_eq!(
            notice("v2-2.0.1", "v2-2.0.0", log()),
            "Ouroboros went back from v2-2.0.1 to v2-2.0.0."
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

    #[test]
    fn each_release_crossed_is_heard_from_before_one_is_heard_twice() {
        let log = serde_json::from_str(
            r#"{"versions":[
            {"version":"v2-2.0.4","changes":["Four a.","Four b.","Four c."]},
            {"version":"v2-2.0.3","changes":[]},
            {"version":"v2-2.0.2","changes":["Two a.","Two b."]},
            {"version":"v2-2.0.1","changes":["One a."]}
        ]}"#,
        )
        .unwrap();
        assert_eq!(
            notice("v2-2.0.0", "v2-2.0.4", log),
            "Ouroboros updated from v2-2.0.0 to v2-2.0.4.\n- Four a.\n- Two a.\n- And 4 more."
        );
    }

    #[test]
    fn a_long_change_ends_at_a_sentence() {
        let first = format!("{}.", "word ".repeat(30).trim_end());
        assert_eq!(short(&format!("{first} {first}")), format!("{first} …"));
        // Characters of several bytes, and no sentence to end at.
        let cut = short(&"été ".repeat(100));
        assert_eq!(cut, format!("{} …", "été ".repeat(60).trim_end()));
    }
}
