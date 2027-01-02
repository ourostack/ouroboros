//! How long the red lines that a daemon's start alone explains (`settles`) are left alone. The peer
//! watch and `ouro-v2 doctor --tell` go by the same rule, each with a time of its own.

use super::{READ_EVERY, SETTLES, TOLD};
use crate::senses::events::{remember, remembered};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// What a doctor's report says of how long its daemon has run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Uptime {
    /// How long it had been up, by its own machine's clock. `None` when it doesn't run, or is an
    /// older build, which doesn't say.
    pub up_ms: Option<u64>,
    /// Which run there last stayed up for [`SETTLES`]: when it started, by that machine's clock, so
    /// it is only compared with what the same machine said before. 0 for none. `None` when it
    /// doesn't say.
    pub settled_run: Option<u64>,
}

impl Uptime {
    /// From the `data` of a report.
    pub fn of(data: &Value) -> Self {
        Self {
            up_ms: data["up_ms"].as_u64(),
            settled_run: data["settled_run"].as_u64(),
        }
    }
}

/// How much longer, in milliseconds, such lines are left alone for a daemon that says it has been
/// up for `up.up_ms`. 0 when they are to be told, as for an older build, which doesn't say. `since` is
/// when they were first left alone, and is cleared once that wait no longer counts: a daemon that
/// keeps restarting gets no new one. `settled` is the run that had last settled when that wait began,
/// so a later one shows that the daemon stayed up in between, also when nobody read it then. `read_ms` is when the daemon's doctor was last read.
pub(super) fn left(
    since: &mut Option<u64>,
    settled: &mut Option<u64>,
    read_ms: Option<u64>,
    up: Uptime,
    now_ms: u64,
) -> u64 {
    let most = SETTLES.as_millis() as u64;
    // A daemon that keeps restarting is read at least this often, so after a longer gap (it was
    // dark, or this machine asleep) the last wait was about an earlier start.
    let long_ago = 2 * READ_EVERY.as_millis() as u64;
    let another_start = read_ms.is_none_or(|at| now_ms.saturating_sub(at) > long_ago);
    let young = up.up_ms.filter(|up| *up < most);
    // One that is down between two starts has no time up. That doesn't end its wait, unless it has
    // been long enough for the next start to be another matter.
    let over = match up.up_ms {
        Some(_) => young.is_none(),
        None => since.is_some_and(|at| now_ms.saturating_sub(at) > long_ago),
    };
    // Only a later start counts, so a record that was lost or a clock set back gives no new wait.
    let settled_since = settled
        .zip(up.settled_run)
        .is_some_and(|(was, is)| is > was);
    if another_start || over || settled_since {
        *since = None;
    }
    if since.is_none() || settled.is_none() {
        *settled = up.settled_run;
    }
    let waited = since.map_or(0, |at| now_ms.saturating_sub(at));
    young.map_or(0, |up| most - up.max(waited.min(most)))
}

/// What an agent is told of `areas`, left alone so far. `whose` is whose daemon just started.
pub fn settling_note(whose: &str, areas: &[String]) -> String {
    format!(
        "{whose} daemon had only just started, so red lines that the start explains aren't in this \
         list: {}. Leave those alone; you are told of any that don't clear within {} minutes.",
        areas.join(", "),
        SETTLES.as_secs() / 60
    )
}

/// The daemons whose lines `ouro-v2 doctor --tell` leaves alone for one agent, kept in that agent's
/// `state/events/doctor-settling.json`. Its own runs and `--all` share it, so they share the wait.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Waits(BTreeMap<String, Wait>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Wait {
    since_ms: u64,
    read_ms: u64,
    /// Which run had last settled when it began. A wait an older build saved doesn't say.
    #[serde(default)]
    settled_run: Option<u64>,
}

const WAITS: &str = "doctor-settling";

impl Waits {
    pub fn load(root: &Path) -> Self {
        Self(remembered(root, WAITS))
    }

    pub fn save(&self, root: &Path) -> std::io::Result<()> {
        remember(root, WAITS, &self.0)
    }

    /// Whether the daemon `name` still gets time at `now_ms`, when its doctor said `up`.
    /// `settling` is whether it has lines to leave alone, which starts the wait.
    pub fn leaves(&mut self, name: &str, up: Uptime, settling: bool, now_ms: u64) -> bool {
        let was = self.0.remove(name);
        let mut since = was.map(|wait| wait.since_ms);
        let mut settled_run = was.and_then(|wait| wait.settled_run);
        let read_ms = was.map(|wait| wait.read_ms);
        let left = left(&mut since, &mut settled_run, read_ms, up, now_ms);
        let leaves = settling && left > 0;
        if let Some(since_ms) = since.or(leaves.then_some(now_ms)) {
            let wait = Wait {
                since_ms,
                read_ms: now_ms,
                settled_run,
            };
            self.0.insert(name.into(), wait);
        }
        leaves
    }
}

/// As [`super::told`], for peers with lines left alone. The fleet doctor's next run tells those
/// still red. If none comes within 20 minutes, the watch reads the peer itself.
pub fn told_but_settling(root: &Path, peers: &[&str], now_ms: u64) -> std::io::Result<()> {
    // Twice SETTLES: the agent fixing ourostack/ouroboros#6445 chose it on 2027-01-01, as longer
    // than the 15 minutes between that doctor's runs, so the two don't read at once. A guess.
    let early = READ_EVERY.saturating_sub(2 * SETTLES).as_millis() as u64;
    let mut known: BTreeMap<String, u64> = remembered(root, TOLD);
    known.extend(
        peers
            .iter()
            .map(|p| (p.to_lowercase(), now_ms.saturating_sub(early))),
    );
    remember(root, TOLD, &known)
}
