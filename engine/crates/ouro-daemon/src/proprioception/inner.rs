//! The inner turn's body sense: a habit running on the inner lane (the heartbeat, for most
//! agents) feels the agent's own body before it acts. Proprioception is what is running, its
//! limbs. Interoception is who is waiting on it, what is failing and how much room it has left,
//! plus what will bite soon if nothing is done. All of it is worked out here from the store, the
//! friction queue and the disk, never left for the model to dig up, and shown only on inner
//! turns. Each item shown is counted (`inner.noticed.<kind>`, counts only), so how much the
//! heartbeat catches can be measured.

use crate::heart::obligations::{PROMISE_KINDS, due_ms};
use crate::nerves::friction::Backlog;
use crate::proprioception::now_board::read_now_board;
use ouro_arc::{ArcStore, JobStatus, lifecycle_open, record_due_ms, record_time_ms};
use ouro_sense_host::host::{OWED_WINDOW_MS, owed_orientation};
use ouro_sense_host::steer::ActiveTurn;
use std::collections::BTreeMap;
use std::path::Path;

const HOUR_MS: u64 = 60 * 60 * 1000;
/// Friction reported this many times is a repeated workaround worth acting on.
const REPEATED: u64 = 2;
/// Most repeated friction records shown.
const MAX_FRICTION: usize = 3;
/// A promise due within this long is a need about to bite.
const DUE_IMMINENT_MS: u64 = 6 * HOUR_MS;
/// Free disk below this share of the volume is a need about to bite.
const DISK_LOW_PERCENT: u64 = 10;

/// What every turn sees of the agent's shared now: the now board, and on an inner turn (a habit
/// on the inner lane) the body sense too.
pub(crate) fn shared_now(
    arc: &ArcStore,
    bundle_root: &Path,
    active: &[ActiveTurn],
    session: &str,
    friend_id: Option<&str>,
    inner: bool,
    now_ms: u64,
) -> Vec<String> {
    let board = read_now_board(arc, bundle_root, active, session, friend_id, now_ms);
    let body = inner
        .then(|| {
            body_sense(
                arc,
                bundle_root,
                active,
                session,
                disk_of(bundle_root),
                now_ms,
            )
        })
        .flatten();
    board.render().into_iter().chain(body).collect()
}

/// Free space on the volume holding a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Disk {
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// The volume holding `path`, as `df -Pk` reports it; `None` when it can't be read.
pub fn disk_of(path: &Path) -> Option<Disk> {
    let out = std::process::Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output()
        .ok()?;
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// The second line of `df -Pk`: size and available, in KiB.
fn parse_df(text: &str) -> Option<Disk> {
    let cols: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let total: u64 = cols.get(1)?.parse().ok()?;
    let free: u64 = cols.get(3)?.parse().ok()?;
    Some(Disk {
        free_bytes: free * 1024,
        total_bytes: total * 1024,
    })
}

/// The inner turn's body sense at `now_ms`, given the turns running now and the bundle's disk.
/// `None` when the body is quiet: nothing waiting, failing or about to bite.
pub fn body_sense(
    arc: &ArcStore,
    bundle_root: &Path,
    active: &[ActiveTurn],
    current_session: &str,
    disk: Option<Disk>,
    now_ms: u64,
) -> Option<String> {
    let mut noticed: BTreeMap<&str, u64> = BTreeMap::new();
    let mut lines = Vec::new();

    // Proprioception: the limbs moving now.
    let mut limbs: BTreeMap<&str, usize> = BTreeMap::new();
    for t in active.iter().filter(|t| t.session_id != current_session) {
        *limbs.entry(t.transport.as_str()).or_default() += 1;
    }
    let jobs = arc
        .list_jobs(Some(JobStatus::Running))
        .map(|j| j.len())
        .unwrap_or(0);
    let mut moving: Vec<String> = limbs.iter().map(|(k, n)| format!("{n} {k}")).collect();
    if jobs > 0 {
        moving.push(format!("{jobs} background job(s)"));
    }
    lines.push(format!(
        "- running: {}",
        if moving.is_empty() {
            "nothing else".to_string()
        } else {
            moving.join(", ")
        }
    ));

    // Interoception: who is waiting.
    if let Some(owed) = arc
        .owed_inbound(now_ms.saturating_sub(OWED_WINDOW_MS))
        .ok()
        .and_then(|chats| {
            *noticed.entry("waiting").or_default() += chats.len() as u64;
            owed_orientation(&chats, now_ms)
        })
    {
        lines.push(owed);
    }

    // What is failing.
    let (abandoned, unknown) = arc
        .failing_counts(now_ms.saturating_sub(24 * HOUR_MS))
        .unwrap_or((0, 0));
    if abandoned > 0 || unknown > 0 {
        *noticed.entry("failing").or_default() += abandoned + unknown;
        lines.push(format!(
            "- failing: {abandoned} turn(s) abandoned in the last day, {unknown} send(s) whose \
             delivery is unknown (arc_query turn_attempts / side_effect_journal)"
        ));
    }
    let backlog = Backlog::scan(bundle_root);
    let mut repeated: Vec<_> = backlog
        .open
        .iter()
        .filter(|e| e["occurrences"].as_u64().unwrap_or(1) >= REPEATED)
        .collect();
    repeated.sort_by_key(|e| std::cmp::Reverse(e["occurrences"].as_u64().unwrap_or(1)));
    for e in repeated.iter().take(MAX_FRICTION) {
        *noticed.entry("friction").or_default() += 1;
        lines.push(format!(
            "- repeated friction: {}: {} (reported {} times) [{}]",
            e["component"].as_str().unwrap_or("?"),
            e["symptom"].as_str().unwrap_or("?"),
            e["occurrences"],
            e["fingerprint"].as_str().unwrap_or("?"),
        ));
    }

    // What will bite soon.
    for (title, due) in imminent_promises(arc, now_ms) {
        *noticed.entry("promise").or_default() += 1;
        let when = if due <= now_ms {
            "is overdue".to_string()
        } else {
            format!("is due in {}h", (due - now_ms).div_ceil(HOUR_MS))
        };
        lines.push(format!("- about to bite: promise \"{title}\" {when}"));
    }
    if let Some(d) = disk.filter(|d| d.total_bytes > 0) {
        let percent = d.free_bytes * 100 / d.total_bytes;
        if percent < DISK_LOW_PERCENT {
            *noticed.entry("disk").or_default() += 1;
            lines.push(format!(
                "- about to bite: disk {percent}% free ({} GiB) on the bundle's volume",
                d.free_bytes >> 30
            ));
        }
    }

    for (kind, n) in &noticed {
        if *n > 0 {
            let _ = arc.incr_counter(&format!("inner.noticed.{kind}"), *n);
        }
    }
    if lines.len() == 1 {
        return None;
    }
    Some(format!(
        "body (your inner turn: you feel your own body here; act on what is waiting, failing or \
         about to bite, and message the owner only when it matters):\n{}",
        lines.join("\n")
    ))
}

/// Open promises due within [`DUE_IMMINENT_MS`] (or overdue), soonest first.
fn imminent_promises(arc: &ArcStore, now_ms: u64) -> Vec<(String, u64)> {
    let mut out: Vec<(String, u64)> = PROMISE_KINDS
        .iter()
        .flat_map(|kind| {
            arc.list(kind)
                .unwrap_or_default()
                .into_iter()
                .filter(move |r| lifecycle_open(kind, &r.body) == Some(true))
        })
        .filter_map(|r| {
            let due = due_ms(record_due_ms(&r.body), record_time_ms(&r.body))?;
            let title = ["content", "title", "summary"]
                .iter()
                .find_map(|k| r.body[*k].as_str())
                .unwrap_or(&r.id)
                .to_string();
            (due <= now_ms.saturating_add(DUE_IMMINENT_MS)).then_some((title, due))
        })
        .collect();
    out.sort_by_key(|(_, due)| *due);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_df_and_refuses_what_it_cannot_parse() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s1 1000 900 100 90% /\n";
        assert_eq!(
            parse_df(df),
            Some(Disk {
                free_bytes: 100 * 1024,
                total_bytes: 1000 * 1024
            })
        );
        assert_eq!(parse_df("garbage"), None);
        // `df` is a Unix tool; elsewhere the body sense goes without the disk line.
        assert_eq!(disk_of(Path::new("/")).is_some(), cfg!(unix));
    }
}
