//! What changed since this habit last felt the body. The Now board still holds the work.

pub(crate) mod fix;
mod own;

use crate::heart::notes::{self, Past};
use crate::heart::obligations::{ASKED, PROMISE_KINDS, due_ms, unkept};
use crate::proprioception::now_board::View;
use crate::proprioception::related::Desk;
use crate::senses::peers;
use ouro_arc::{
    ArcStore, JobStatus, KIND_HABITS, KIND_OBLIGATIONS, OwedChat, extract_habit_status,
    lifecycle_open, record_due_ms, record_time_ms,
};
use ouro_core::ModelExecutor;
use ouro_core::cut::cut;
use ouro_core::exec::OutputOnceEnded;
use ouro_core::redact::SecretRedactor;
use ouro_mind::prompt::neutralize_turn_context_tags;
use ouro_sense_host::host::{OWED_ORIENT_AFTER_MS, OWED_WINDOW_MS};
use ouro_sense_host::steer::ActiveTurn;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const HOUR_MS: u64 = 60 * 60 * 1000;
const DUE_IMMINENT_MS: u64 = 6 * HOUR_MS;
const TOKEN_SOON_MS: u64 = 5 * 60 * 1000;
const DISK_LOW_PERCENT: u64 = 10;

pub(crate) fn shared_now(
    view: &View<'_>,
    inner: Option<&dyn ModelExecutor>,
    now_ms: u64,
    redactor: &SecretRedactor,
) -> Vec<String> {
    with_desk(view, inner, now_ms, None, None, redactor)
}

/// The body's reading and the Now board, with their secrets out. `turn` is the key of the turn this
/// is for, the same when a restart runs it again. A habit run by hand has none.
pub(crate) fn with_desk(
    view: &View<'_>,
    inner: Option<&dyn ModelExecutor>,
    now_ms: u64,
    desk: Option<&Desk>,
    turn: Option<&str>,
    redactor: &SecretRedactor,
) -> Vec<String> {
    let board = view.board(now_ms, desk);
    let body = inner.map(|model| {
        sense_in(
            turn,
            view.arc,
            view.bundle_root,
            &view.steering.active(None),
            view.session,
            disk_of(view.bundle_root),
            model.cached_token_expiry_ms(),
            &|| notes::past(view.arc, view.bundle_root, now_ms, &notes::on_github),
            now_ms,
        )
        .redacted(redactor)
    });
    let board = board.render().map(|text| redactor.redact_elsewhere(&text));
    body.into_iter().chain(board).collect()
}

/// What a habit reads of its body.
struct Felt {
    text: String,
    /// Whether this beat is the agent's own.
    own: bool,
}

impl Felt {
    /// An own beat quotes the agent's page for it to use and rewrite, so its links keep working.
    /// Any other reading quotes other sessions.
    fn redacted(&self, redactor: &SecretRedactor) -> String {
        if self.own {
            redactor.redact(&self.text)
        } else {
            redactor.redact_elsewhere(&self.text)
        }
    }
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
        .output_once_ended()
        .ok()?;
    parse_df(&String::from_utf8_lossy(&out.stdout))
}

/// The second line of `df -Pk`: size and available, in KiB.
fn parse_df(text: &str) -> Option<Disk> {
    let cols: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let total: u64 = cols.get(1)?.parse().ok()?;
    let free: u64 = cols.get(3)?.parse().ok()?;
    Some(Disk {
        free_bytes: free.checked_mul(1024)?,
        total_bytes: total.checked_mul(1024)?,
    })
}

/// A habit's local baseline. Keep only numbers and opaque identities, never chat text,
/// errors, promises or credentials.
#[derive(Default, Serialize, Deserialize)]
struct Baseline {
    at: Option<u64>,
    running: Level,
    abandoned: Level,
    unknown: Level,
    open: BTreeSet<String>,
    disk: Option<u64>,
    /// Heartbeats since the last that was the agent's own. An older build's reading has none.
    #[serde(default)]
    since_own: u64,
    /// The key of the last heartbeat counted, and whether it was the agent's own.
    #[serde(default)]
    last_beat: Option<(String, bool)>,
}

impl Baseline {
    /// Counts this heartbeat, and says whether it is the agent's own. One that somebody waiting
    /// takes is still due at the next. A beat run again after a restart is what it was before.
    fn own_beat(&mut self, turn: &str, every: Option<u64>, somebody_waiting: bool) -> bool {
        if let Some((last, own)) = &self.last_beat
            && turn == last
        {
            return *own;
        }
        self.since_own = self.since_own.saturating_add(1);
        let own = every.is_some_and(|n| self.since_own >= n) && !somebody_waiting;
        if own {
            self.since_own = 0;
        }
        self.last_beat = Some((turn.into(), own));
        own
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Level {
    recent: Vec<u64>,
    last_high: Option<u64>,
    shown: u64,
}

impl Level {
    /// Two successive readings above the previous five's median. Confirm only the part
    /// seen twice. A healthy reading resets the streak; a spike never sets the norm.
    fn rise(&mut self, value: u64) -> Option<(u64, u64)> {
        if value == 0 {
            *self = Self::default();
        }
        let mut sorted = self.recent.clone();
        sorted.sort_unstable();
        let usual = if sorted.len() < 3 {
            0
        } else {
            sorted[sorted.len() / 2]
        };
        self.shown = self.shown.min(value);
        let high = (value > usual).then_some(value);
        let confirmed = high.zip(self.last_high).map(|(a, b)| a.min(b));
        self.last_high = high;
        self.recent.push(value);
        if self.recent.len() > 5 {
            self.recent.remove(0);
        }
        let raised = confirmed.filter(|&v| v > self.shown)?;
        self.shown = raised;
        Some((raised, usual))
    }
}

fn key(fields: &[&str]) -> String {
    let mut digest = Sha256::new();
    for field in fields {
        digest.update((field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn chat_tag(inbound_key: &str) -> String {
    key(&["chat", inbound_key])
}

fn chat_label(chat: &OwedChat) -> String {
    label(&format!("{}:{}", chat.transport, chat.conversation_id))
}

/// One telling of a promise: heard again when it goes from soon to late, and when what kept it
/// falls through.
fn promise_tag(at: u64, kind: &str, id: &str, unkept: bool, now: u64) -> String {
    key(&[
        kind,
        id,
        &at.to_string(),
        if at <= now { "late" } else { "soon" },
        if unkept { "unkept" } else { "" },
    ])
}

fn label(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&neutralize_turn_context_tags(&flat), 96)
}

#[derive(Default)]
struct Changes {
    summary: Vec<String>,
    details: Vec<String>,
    noticed: Vec<(&'static str, u64)>,
    obligations: Vec<String>,
}

impl Changes {
    fn add(&mut self, kind: &'static str, n: u64, summary: String, action: String) {
        self.summary.push(summary);
        self.details.push(format!("- {action}"));
        self.noticed.push((kind, n));
    }

    fn render(self, arc: &ArcStore, heartbeat: bool) -> String {
        for (kind, n) in self.noticed {
            let _ = arc.incr_counter(&format!("inner.noticed.{kind}"), n);
        }
        if self.details.is_empty() {
            if !self.obligations.is_empty() {
                return format!("body: steady — {}", self.obligations.join("; "));
            }
            return if heartbeat {
                "body: steady — call rest with reason “nothing changed” unless this habit or Now has work for you.".into()
            } else {
                "body: steady — follow this habit.".into()
            };
        }
        let lead = self
            .summary
            .into_iter()
            .take(2)
            .collect::<Vec<_>>()
            .join(", ");
        let mut text = format!(
            "body: stretched: {lead} — act on these changes:\n{}",
            self.details.join("\n")
        );
        for action in self.obligations {
            text.push_str(&format!("\n- {action}"));
        }
        text
    }
}

/// What changed in the body since this session's last reading. Quiet readings say “steady”. Only a
/// heartbeat in a `turn` can be the agent's own: one run by hand is the round somebody asked for.
#[allow(clippy::too_many_arguments)]
fn sense_in(
    turn: Option<&str>,
    arc: &ArcStore,
    root: &Path,
    active: &[ActiveTurn],
    session: &str,
    disk: Option<Disk>,
    expires: Option<u64>,
    past: &dyn Fn() -> Vec<Past>,
    now: u64,
) -> Felt {
    read_body(
        turn, arc, root, active, session, disk, expires, past, now,
    )
    .unwrap_or_else(|_| Felt {
        text: "body: incomplete — check unanswered turns and open promises with arc_query before resting.".into(),
        own: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn read_body(
    turn: Option<&str>,
    arc: &ArcStore,
    root: &Path,
    active: &[ActiveTurn],
    session: &str,
    disk: Option<Disk>,
    expires: Option<u64>,
    past: &dyn Fn() -> Vec<Past>,
    now: u64,
) -> ouro_arc::Result<Felt> {
    let running = active.iter().filter(|t| t.session_id != session).count()
        + arc.list_jobs(Some(JobStatus::Running))?.len();
    let day_ago = now.saturating_sub(24 * HOUR_MS);
    let (abandoned, unknown) = arc.failures_since(day_ago)?;
    let chats = arc.owed_inbound(now.saturating_sub(OWED_WINDOW_MS))?;
    let streaks = fix::streaks(arc, root, &chats)?;
    let heartbeat = session == "habit:heartbeat";
    // Promises are the heartbeat's to follow up, so one habit hears of each; while none is active,
    // any does.
    let mine = heartbeat
        || arc
            .get_record(KIND_HABITS, "heartbeat")?
            .is_none_or(|h| !extract_habit_status(&h.body).eq_ignore_ascii_case("active"));
    let mut due = Vec::new();
    for kind in PROMISE_KINDS.into_iter().filter(|_| mine) {
        for r in arc.list(kind)? {
            if lifecycle_open(kind, &r.body) == Some(true)
                && let Some(at) = due_ms(
                    record_due_ms(&r.body),
                    record_time_ms(&r.body).filter(|_| r.body["status"] != ASKED),
                )
                && at <= now.saturating_add(DUE_IMMINENT_MS)
            {
                due.push((at, kind, r.id, unkept(arc, root, &r.body)));
            }
        }
    }
    due.sort_unstable();
    let reading = Reading {
        running,
        abandoned,
        unknown,
        chats,
        streaks,
        due,
        past: if heartbeat { past() } else { Vec::new() },
        disk,
        expires,
        ends: if mine {
            sign_ins_ending(root, now)
        } else {
            Vec::new()
        },
        now,
        heartbeat,
    };
    let beat = turn
        .filter(|_| heartbeat)
        .map(|turn| (turn, own::Page::read(root)));
    let felt = arc.observe_body(session, |last: &mut Baseline| match &beat {
        // What changed is left unread, so the next beat still tells it.
        Some((turn, page)) if last.own_beat(turn, page.every(), reading.somebody_waiting(last)) => {
            Err(page.render(&reading.waiting()))
        }
        _ => Ok(reading.compare(last)),
    })?;
    let own = felt.is_err();
    let text = felt.map_or_else(|own| own, |changes| changes.render(arc, heartbeat));
    Ok(Felt { text, own })
}

/// The agent's own sign-ins that end soon, as its doctor last told: each name, its end, and what to
/// do. One that waits for another copy to be told isn't said.
fn sign_ins_ending(root: &Path, now: u64) -> Vec<(String, u64, &'static str)> {
    let agent = root.file_stem().unwrap_or_default().to_string_lossy();
    let own = ["copilot", "mcp"].map(|area| format!("{agent} {area}: {}", peers::SIGN_IN_ENDS));
    let ending = |end: peers::Ending| {
        let [copilot, server] = own.each_ref().map(|own| end.key.strip_prefix(own));
        let todo = match end.quiet.as_deref() {
            None => {
                "replace it before then, and ask your person only once; `ouro-v2 doctor --probe` says how"
            }
            // Doctor takes a newer Copilot token from the vault by itself; a tool server keeps its own.
            Some(peers::ELSEWHERE) if server.is_some() => {
                "another of your copies was told and asks your person if it must, so don't ask too; this machine keeps the old sign-in until you sign in here with what that copy got, and `ouro-v2 doctor --probe` says how"
            }
            Some(peers::ELSEWHERE) => {
                "another of your copies was told and has it, so don't ask your person too"
            }
            Some(_) => return None,
        };
        Some((copilot.or(server)?.to_string(), end.ends_ms, todo))
    };
    peers::endings(root, now)
        .into_iter()
        .filter_map(ending)
        .collect()
}

struct Reading {
    running: usize,
    abandoned: u64,
    unknown: Vec<ouro_arc::UnconfirmedSend>,
    chats: Vec<OwedChat>,
    streaks: Vec<fix::Streak>,
    /// When each promise is due, its kind and id, and why nothing is set to keep it.
    due: Vec<(u64, &'static str, String, Option<String>)>,
    /// Notes past what they waited for.
    past: Vec<Past>,
    disk: Option<Disk>,
    expires: Option<u64>,
    /// The sign-ins that end soon ([`sign_ins_ending`]).
    ends: Vec<(String, u64, &'static str)>,
    now: u64,
    heartbeat: bool,
}

impl Reading {
    /// An unanswered message, or a promise to somebody that is overdue with nothing set to keep
    /// it, that this habit hasn't been told of. One it has been told of stays in sight, and would
    /// otherwise take every beat for as long as it stood.
    fn somebody_waiting(&self, last: &Baseline) -> bool {
        self.chats
            .iter()
            .filter_map(OwedChat::newest)
            .any(|m| !last.open.contains(&chat_tag(&m.inbound_key)))
            || self.due.iter().any(|(at, kind, id, unkept)| {
                *at <= self.now
                    && *kind == KIND_OBLIGATIONS
                    && unkept.is_some()
                    && !last
                        .open
                        .contains(&promise_tag(*at, kind, id, true, self.now))
            })
    }

    /// The chats still waiting for an answer.
    fn waiting(&self) -> Vec<String> {
        self.chats.iter().map(chat_label).collect()
    }

    fn compare(self, last: &mut Baseline) -> Changes {
        let Self {
            running,
            abandoned,
            unknown,
            chats,
            streaks,
            due,
            past,
            disk,
            expires,
            ends,
            now,
            heartbeat,
        } = self;
        let mut changes = Changes::default();
        let mut open = BTreeSet::new();
        let mut fresh = |id: String| {
            let new = !last.open.contains(&id);
            open.insert(id) && new
        };
        let mut waiting = Vec::new();
        let mut new = 0;
        for chat in &chats {
            if chat
                .oldest_ms()
                .is_some_and(|at| now.saturating_sub(at) >= OWED_ORIENT_AFTER_MS)
                && let Some(message) = chat.newest()
            {
                new += u64::from(fresh(chat_tag(&message.inbound_key)));
                waiting.push(chat_label(chat));
            }
        }
        if !waiting.is_empty() {
            let count = format!(
                "{} chat{} waiting",
                waiting.len(),
                if waiting.len() == 1 { "" } else { "s" }
            );
            let names = waiting
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let action = format!(
                "{count}: read inbound_journal with arc_query and check replies with peek_session for {names}"
            );
            if new > 0 {
                changes.add("waiting", new, count, action);
            } else {
                changes.obligations.push(action);
            }
        } else if !chats.is_empty() {
            changes
                .obligations
                .push("check recently unanswered messages with arc_query before resting".into());
        }
        let mut still_due = Vec::new();
        let mut shown = 0;
        for (at, kind, id, unkept) in &due {
            let overdue = *at <= now;
            let tag = promise_tag(*at, kind, id, unkept.is_some(), now);
            if (shown < 3 || last.open.contains(&tag)) && fresh(tag) {
                shown += 1;
                let when = if overdue {
                    "overdue".into()
                } else {
                    format!("in {}h", (at - now).div_ceil(HOUR_MS))
                };
                let lane = if *kind == ouro_arc::KIND_OBLIGATIONS_INNER {
                    "inner"
                } else {
                    "outward"
                };
                let unkept = unkept
                    .as_deref()
                    .map(|why| format!(", {why}"))
                    .unwrap_or_default();
                changes.add("promise", 1, format!("promise {when}"),
                        format!("coming due: promise [{}] {when}{unkept} — check {lane} obligations with arc_query, follow up, then update it with track_promise", label(id)));
            } else {
                still_due.push(label(id));
            }
        }
        if !still_due.is_empty() {
            let ids = still_due
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            changes.obligations.push(format!(
                "follow up on {} open promise(s) in Now and arc_query: {ids}",
                still_due.len()
            ));
        }
        // By its words, since a line's number moves when another is edited.
        let mut told: BTreeMap<String, Vec<&Past>> = BTreeMap::new();
        for p in &past {
            let place = p.place.split(':').next().unwrap_or_default();
            let tag = key(&["past", place, &p.what]);
            told.entry(tag).or_default().push(p);
        }
        let (new, left): (Vec<_>, Vec<_>) =
            told.into_iter().partition(|(tag, _)| fresh(tag.clone()));
        let new: Vec<&Past> = new.into_iter().flat_map(|(_, p)| p).collect();
        if !new.is_empty() {
            let count = format!("{} note(s) to settle", new.len());
            let list: String = new
                .iter()
                .map(|p| format!("\n  - {}", neutralize_turn_context_tags(&p.to_string())))
                .collect();
            let action = format!(
                "{count} — rewrite or delete a psyche line, take a card's next step, keep or close a promise:{list}"
            );
            changes.add("past_note", new.len() as u64, count, action);
        }
        if !left.is_empty() {
            let places: BTreeSet<&str> = left
                .iter()
                .flat_map(|(_, p)| p)
                .map(|p| p.place.as_str())
                .collect();
            let places: Vec<&str> = places.into_iter().collect();
            changes
                .obligations
                .push(format!("notes still to settle: {}", places.join(", ")));
        }
        if let Some(at) = expires.filter(|&at| at <= now.saturating_add(TOKEN_SOON_MS)) {
            let expired = at <= now;
            if fresh(key(&[
                "token",
                &at.to_string(),
                if expired { "expired" } else { "soon" },
            ])) {
                let when = if expired {
                    "expired".into()
                } else {
                    format!("expires in {}m", (at - now).div_ceil(60_000))
                };
                changes.add("token", 1, format!("inner token {when}"),
                        format!("coming due: inner provider token {when} — check automatic renewal on the next request; use sense_status if it fails"));
            }
        }
        for (name, at, todo) in &ends {
            let what = format!(
                "the `{}` sign-in ends on {}",
                label(name),
                ouro_arc::format_iso8601_utc(*at)
            );
            if fresh(key(&["sign_in", name, &at.to_string()])) {
                changes.add(
                    "sign_in",
                    1,
                    "a sign-in ends soon".into(),
                    format!("coming due: {what} — {todo}"),
                );
            } else {
                changes.obligations.push(format!("{what}: {todo}"));
            }
        }
        if let Some(disk) = disk.filter(|d| d.total_bytes > 0) {
            let percent =
                (u128::from(disk.free_bytes) * 100 / u128::from(disk.total_bytes)).min(100) as u64;
            if percent < DISK_LOW_PERCENT && last.disk.is_none_or(|previous| percent < previous) {
                changes.add("disk", 1, format!("disk at {percent}%"),
                        format!("coming due: disk {percent}% free — check the bundle's storage before writing more"));
            }
            last.disk = Some(percent);
        }
        let mut shown = 0;
        for streak in &streaks {
            if let Some(action) = &streak.handoff {
                let tag = key(&["fix", &streak.id, action]);
                if heartbeat && (shown < 3 || last.open.contains(&tag)) && fresh(tag) {
                    shown += 1;
                    changes.add("fix", 1, "repair follow-up".into(), action.clone());
                }
            } else if (shown < 3 || last.open.contains(&streak.id)) && fresh(streak.id.clone()) {
                shown += 1;
                changes.add("friction", 1, format!("{} reports", streak.count),
                        format!("{} reports of the same {} failure — check sense_status; leave the fix to the scheduled heartbeat", streak.count, streak.source));
            }
        }
        last.open = open;
        if last.at.is_none_or(|at| now > at) {
            last.at = Some(now);
            let count = unknown.len() as u64;
            if let Some((raised, usual)) = last.unknown.rise(count) {
                let summary = format!("{count} unconfirmed sends in 24h");
                let mut warning = format!(
                    "{summary} (usual {usual}) — check each chat with peek_session before sending again:"
                );
                for send in unknown {
                    let recipient = send
                        .recipient
                        .as_deref()
                        .unwrap_or("recipient not recorded");
                    let recipient =
                        neutralize_turn_context_tags(recipient).replace(['\n', '\r'], " ");
                    let reason = label(send.reason.as_deref().unwrap_or("no delivery receipt"));
                    warning.push_str(&format!("\n  - {recipient}: {reason}"));
                }
                changes.add("failing", raised, summary, warning);
            }
            for (level, n, kind, what, action) in [
                (
                    &mut last.abandoned,
                    abandoned,
                    "failing",
                    "abandoned turns in 24h",
                    "inspect turn_attempts with arc_query",
                ),
                (
                    &mut last.running,
                    running as u64,
                    "running",
                    "active turns and jobs",
                    "check Now and jobs with arc_query before starting more",
                ),
            ] {
                if let Some((raised, usual)) = level.rise(n) {
                    changes.add(
                        kind,
                        raised,
                        format!("{raised} {what}"),
                        format!("{raised} {what} (usual {usual}) — {action}"),
                    );
                }
            }
        }
        changes
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A heartbeat run by hand, which always tells what changed.
    #[allow(clippy::too_many_arguments)]
    fn sense(
        arc: &ArcStore,
        root: &Path,
        active: &[ActiveTurn],
        session: &str,
        disk: Option<Disk>,
        expires: Option<u64>,
        past: &dyn Fn() -> Vec<Past>,
        now: u64,
    ) -> String {
        sense_in(None, arc, root, active, session, disk, expires, past, now).text
    }

    #[test]
    fn a_heartbeat_run_by_hand_is_never_its_own_and_uses_none_of_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("body.db")).unwrap();
        let beat = |turn: Option<&str>| {
            let past = &Vec::new;
            let session = "habit:heartbeat";
            sense_in(turn, &arc, dir.path(), &[], session, None, None, past, 1).own
        };
        for turn in [
            None,
            None,
            None,
            None,
            Some("a"),
            Some("b"),
            Some("c"),
            None,
        ] {
            assert!(!beat(turn), "{turn:?}");
        }
        assert!(beat(Some("d")));
    }

    #[test]
    fn a_beat_run_again_after_a_restart_is_what_it_was() {
        let mut last = Baseline::default();
        let mut own = |turn: &str| last.own_beat(turn, Some(2), false);
        assert_eq!(
            ["a", "a", "b", "b", "c", "d"].map(&mut own),
            [false, false, true, true, false, true]
        );
    }

    #[test]
    fn a_reading_an_older_build_kept_still_loads() {
        let old = r#"{"at":1,"running":{"recent":[],"last_high":null,"shown":0},
            "abandoned":{"recent":[],"last_high":null,"shown":0},
            "unknown":{"recent":[],"last_high":null,"shown":0},"open":["x"],"disk":9}"#;
        let last: Baseline = serde_json::from_str(old).unwrap();
        assert_eq!((last.since_own, last.disk), (0, Some(9)));
    }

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

    #[test]
    fn a_spike_is_quiet_but_a_sustained_rise_above_usual_speaks_once() {
        let mut level = Level::default();
        let rises: Vec<_> = [0, 7, 0, 2, 2, 2, 2, 2, 8, 2, 3, 3, 3, 0, 2, 2]
            .into_iter()
            .filter_map(|n| level.rise(n))
            .collect();
        assert_eq!(rises, [(2, 0), (3, 2), (2, 0)]);
        let mut level = Level::default();
        let rises: Vec<_> = [0, 1, 100, 100]
            .into_iter()
            .filter_map(|n| level.rise(n))
            .collect();
        assert_eq!(rises, [(1, 0), (100, 1)]);
    }

    #[test]
    fn disk_and_expiry_crossings_survive_restart_and_rearm_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let read = |now, free_bytes, expiry| {
            let arc = ArcStore::open(&root.join("body.db")).unwrap();
            sense(
                &arc,
                root,
                &[],
                "habit:heartbeat",
                Some(Disk {
                    free_bytes,
                    total_bytes: 100,
                }),
                expiry,
                &Vec::new,
                now,
            )
        };
        assert!(read(0, 10, None).contains("call rest"));
        let low = read(1, 8, Some(60_001));
        assert!(
            low.starts_with("body: stretched")
                && low.contains("expires in 1m")
                && low.contains("disk 8% free"),
            "{low}"
        );
        assert!(read(2, 8, Some(60_001)).contains("call rest"));
        let worse = read(60_001, 5, Some(60_001));
        assert!(
            worse.contains("expired") && worse.contains("disk 5% free"),
            "{worse}"
        );
        assert!(read(60_002, 40, Some(HOUR_MS)).contains("call rest"));
        assert!(read(60_003, 8, None).contains("disk 8% free"));
        let arc = ArcStore::open(&root.join("body.db")).unwrap();
        assert_eq!(arc.counter("inner.noticed.disk").unwrap(), 3);
        assert_eq!(arc.counter("inner.noticed.token").unwrap(), 2);
    }

    #[test]
    fn an_unconfirmed_send_warning_pairs_each_chat_with_its_reason_and_omits_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("body.db")).unwrap();
        let read = |now| body_at(&arc, dir.path(), now);
        let long_chat = "garden".repeat(20);
        for (key, transport, chat, thread, why) in [
            (
                "a",
                "imessage",
                "orchard",
                "ignored",
                "sense did not answer in time",
            ),
            (
                "b",
                "telegram",
                &long_chat,
                "topic1",
                "reply lost\non disconnect",
            ),
            ("c", "imessage", "kitchen", "ignored", "helper offline"),
            ("d", "telegram", &long_chat, "topic2", "no response"),
        ] {
            let payload = json!({
                "transport":transport, "conversation_id":chat, "thread_id":thread, "text":"private message"
            });
            arc.begin_side_effect_with_payload(&blind(key), &payload, None, 1)
                .unwrap();
            if key == "c" {
                assert!(arc.record_failed_send(key, Some(1), why, 2).unwrap());
            } else {
                arc.unconfirmed_send(key, why, false, 2).unwrap();
            }
        }
        for action in ["voice_call", "sense.reaction"] {
            arc.begin_side_effect(
                &ouro_arc::SideEffectAttempt {
                    action,
                    ..blind(action)
                },
                1,
            )
            .unwrap();
            arc.quarantine_side_effect(action, 2).unwrap();
        }
        assert!(!read(3).contains("unconfirmed sends"));
        let body = read(4);
        assert!(body.contains("3 unconfirmed sends in 24h"), "{body}");
        for (chat, why) in [
            (
                String::from("imessage:orchard"),
                "sense did not answer in time",
            ),
            (
                format!("telegram:{long_chat}#topic1"),
                "reply lost on disconnect",
            ),
            (format!("telegram:{long_chat}#topic2"), "no response"),
        ] {
            assert!(
                body.lines()
                    .any(|line| line.contains(&format!("{chat}: {why}"))),
                "{body}"
            );
        }
        assert!(
            !body.contains("kitchen") && !body.contains("private message"),
            "{body}"
        );
        assert!(!read(5).contains("unconfirmed sends"));
        eprintln!("{body}");
    }

    /// A store whose send under each of `keys` became unknown at 1, then read by the agent's body
    /// more than a day later.
    fn unconfirmed_for_a_day(root: &Path, keys: &[&str]) -> ArcStore {
        let arc = ArcStore::open(&root.join("body.db")).unwrap();
        for key in keys {
            unconfirmed(&arc, key, 1);
        }
        let day = 24 * HOUR_MS;
        for now in [day + 2, day + 3] {
            let body = body_at(&arc, root, now);
            assert!(!body.contains("unconfirmed sends"), "{body}");
        }
        arc
    }

    fn blind(key: &str) -> ouro_arc::SideEffectAttempt<'_> {
        ouro_arc::SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: false,
            can_reconcile: false,
        }
    }

    fn unconfirmed(arc: &ArcStore, key: &str, at: u64) {
        arc.begin_side_effect_with_payload(&blind(key), &json!({}), None, at)
            .unwrap();
        arc.recover_side_effects(at).unwrap();
    }

    fn body_at(arc: &ArcStore, root: &Path, now: u64) -> String {
        sense(
            arc,
            root,
            &[],
            "habit:heartbeat",
            None,
            None,
            &Vec::new,
            now,
        )
    }

    #[test]
    fn an_unconfirmed_send_shows_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let arc = unconfirmed_for_a_day(dir.path(), &["stale"]);
        let day = 24 * HOUR_MS;
        unconfirmed(&arc, "fresh", day + 4);
        body_at(&arc, dir.path(), day + 5);
        let body = body_at(&arc, dir.path(), day + 6);
        assert!(body.contains("1 unconfirmed sends in 24h"), "{body}");
    }

    /// #4248: without the warning the agent is only told its turn failed, or nothing at all.
    #[test]
    fn a_reply_unconfirmed_for_over_a_day_keeps_its_warning() {
        let dir = tempfile::tempdir().unwrap();
        let replies = ["out:failed:1", "out:done:1"];
        let arc = unconfirmed_for_a_day(dir.path(), &replies);
        for key in ["failed", "done"] {
            let payload = json!({"params": {"conversation_id": key,
                "content_blocks": [{"kind": "text", "text": "Hi"}]}});
            let event = ouro_arc::InboundEvent {
                transport: "a",
                idempotency_key: key,
                payload: &payload,
            };
            arc.record_inbound(&event, 1).unwrap();
            arc.begin_turn(key, 1, 1).unwrap();
        }
        arc.fail_turn("failed", "too many failed attempts", 0)
            .unwrap();
        arc.complete_turn("done").unwrap();

        let owed = arc.owed_inbound(0).unwrap();
        let told: Vec<_> = (owed.iter().flat_map(|chat| &chat.messages))
            .map(|m| (m.inbound_key.as_str(), m.last_error.as_deref()))
            .collect();
        let lost = Some(ouro_arc::REPLY_UNCONFIRMED);
        assert_eq!(told, [("failed", lost), ("done", lost)]);
    }

    /// #4247: whoever got the first one would get it twice.
    #[test]
    fn a_send_unconfirmed_for_over_a_day_is_not_made_again_under_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let arc = unconfirmed_for_a_day(dir.path(), &["plain", "with payload"]);
        let now = 24 * HOUR_MS + 4;
        let again = arc.begin_side_effect(&blind("plain"), now).unwrap();
        assert!(
            matches!(again, ouro_arc::AttemptOutcome::Existing(_)),
            "{again:?}"
        );
        let again = arc
            .begin_side_effect_with_payload(&blind("with payload"), &json!({}), None, now)
            .unwrap();
        assert!(
            matches!(
                again,
                ouro_arc::SideEffectWithPayloadOutcome::Existing { .. }
            ),
            "{again:?}"
        );
    }

    #[test]
    fn heartbeat_waits_for_the_report_and_the_one_matching_pull_request() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let arc = ArcStore::open_bundle(root).unwrap();
        for (slug, repos, step) in [
            (
                "report",
                "  - name: a/tool",
                "#1422 once a real report arrives from a build with #1423",
            ),
            (
                "merge",
                "  - name: a/app\n  - name: a/requests",
                "When #1447 merges",
            ),
        ] {
            let card = root.join("desk/work").join(slug);
            std::fs::create_dir_all(&card).unwrap();
            std::fs::write(
                card.join("task.md"),
                format!("---\nstatus: processing\nrepos:\n{repos}\n---\n**Next step:** {step}\n"),
            )
            .unwrap();
        }
        let merge = ouro_arc::parse_iso8601_utc_ms("2026-12-27T04:02:00Z").unwrap();
        let beat = |now| {
            let merged = |number: u64, at: &str| {
                serde_json::json!({
                    "number": number, "state": "closed", "pull_request": {"merged_at": at}
                })
                .to_string()
            };
            let github = |path: &str| match path {
                "repos/a/tool/issues/1423" => Ok(merged(1423, "2026-12-26T08:00:00Z")),
                "repos/a/app/issues/1447" if now >= merge => {
                    Ok(merged(1447, "2026-12-27T04:02:00Z"))
                }
                "repos/a/app/issues/1447" => Ok(r#"{"number":1447,"state":"open"}"#.into()),
                "repos/a/requests/issues/1447" => Err("gh: Not Found (HTTP 404)".into()),
                "repos/a/requests/issues?state=all&per_page=1" => Ok("[]".into()),
                other => Err(format!("unexpected request: {other}")),
            };
            let past = || notes::past(&arc, root, now, &github);
            sense(&arc, root, &[], "habit:heartbeat", None, None, &past, now)
        };
        for now in [merge - 2, merge - 1] {
            let body = beat(now);
            assert!(body.starts_with("body: steady — call rest"), "{body}");
        }
        let body = beat(merge);
        assert!(body.contains("1 note(s) to settle"), "{body}");
        assert!(
            body.contains("card work/merge: \"When #1447\", but a/app#1447 merged"),
            "{body}"
        );
        assert_eq!(
            beat(merge + 1),
            "body: steady — notes still to settle: card work/merge"
        );
    }

    #[test]
    fn a_sign_in_that_ends_soon_stays_in_view_and_only_the_copy_that_was_told_asks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("nora.ouro");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let arc = ArcStore::open_bundle(&root).unwrap();
        let read = |quiet: Option<&str>, now| {
            let mut told = serde_json::json!({"says": "s", "at_ms": 1, "probe": true, "ends_ms": 20 * HOUR_MS});
            told["quiet"] = serde_json::json!(quiet);
            let other = serde_json::json!({"says": "s", "ends_ms": 20 * HOUR_MS});
            let said = serde_json::json!({"nora copilot: sign_in_ends github-copilot": told,
                "nora mcp: sign_in_ends recipes": told,
                "kit copilot: sign_in_ends github-copilot-second": other});
            std::fs::write(peers::doctor_said(&root), said.to_string()).unwrap();
            sense(
                &arc,
                &root,
                &[],
                "habit:heartbeat",
                None,
                None,
                &Vec::new,
                now,
            )
        };
        assert!(read(Some(peers::HELD), 1).contains("call rest"));
        let first = read(None, 2);
        assert!(
            first.contains("coming due: the `github-copilot` sign-in ends on 1970-01-01T20:00:00")
                && first.contains("the `recipes` sign-in ends on 1970-01-01T20:00:00")
                && first.contains("ask your person only once")
                && !first.contains("second"),
            "{first}"
        );
        let again = read(Some(peers::ELSEWHERE), 3);
        assert!(
            again.starts_with("body: steady — the `github-copilot` sign-in ends on")
                && again.contains("don't ask your person too")
                && again.contains("this machine keeps the old sign-in"),
            "{again}"
        );
        assert!(read(None, 20 * HOUR_MS).contains("call rest"));
    }

    #[test]
    fn a_note_past_its_time_is_told_once_to_the_heartbeat_then_only_named_while_it_stands() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let read = |session: &str, line: u8| {
            let note = || Past {
                place: format!("psyche/TACIT.md:{line}"),
                what: "\"until 2026-12-20\", which has passed".into(),
                ago: None,
            };
            let past = || vec![note()];
            sense(&arc, dir.path(), &[], session, None, None, &past, 1)
        };
        assert!(!read("habit:other", 5).contains("TACIT"));
        let first = read("habit:heartbeat", 5);
        assert!(
            first.contains("\n  - psyche/TACIT.md:5: \"until 2026-12-20\", which has passed"),
            "{first}"
        );
        assert_eq!(
            read("habit:heartbeat", 4),
            "body: steady — notes still to settle: psyche/TACIT.md:4"
        );
    }

    #[test]
    fn a_due_promise_is_told_once_to_the_heartbeat_and_again_if_its_work_falls_through() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let task = |status: &str| {
            let body = serde_json::json!({"id": "tell", "title": "t", "prompt": "p",
                "schedule": "1h", "enabled": true, "one_shot": true, "status": status,
                "target_sense": "imessage", "target_conversation_id": "c"});
            match arc.get_record("scheduled_tasks", "tell").unwrap() {
                Some(old) => arc.cas_update("scheduled_tasks", "tell", old.generation, &body),
                None => arc.put_record("scheduled_tasks", "tell", &body),
            }
            .unwrap();
        };
        task("active");
        let promise = serde_json::json!({"content": "x", "status": "pending",
            "dueAt": "2026-12-19", "keptBy": "tell"});
        arc.put_record("obligations", "p1", &promise).unwrap();
        let now = ouro_arc::parse_iso8601_utc_ms("2026-12-20T12:00:00Z").unwrap();
        let told = |session: &str| {
            sense(&arc, dir.path(), &[], session, None, None, &Vec::new, now)
                .contains("coming due: promise [p1] overdue")
        };
        // With no heartbeat to run, whichever habit runs hears it.
        assert!(told("habit:other"));
        let paused = serde_json::json!({"status": "paused"});
        let put = arc.put_record(KIND_HABITS, "heartbeat", &paused).unwrap();
        assert!(told("habit:another"));
        let active = serde_json::json!({"status": "active"});
        arc.cas_update(KIND_HABITS, "heartbeat", put, &active)
            .unwrap();
        assert!(!told("habit:third"));
        assert!(told("habit:heartbeat"));
        assert!(!told("habit:heartbeat"));
        task("undelivered");
        assert!(told("habit:heartbeat"));
        assert!(!told("habit:heartbeat"));
    }
}
