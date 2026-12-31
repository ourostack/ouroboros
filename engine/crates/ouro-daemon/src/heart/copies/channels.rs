//! Which computer has each of the agent's channels.
//!
//! A channel moves with `ouro connect` or `ouro-v2 senses --bring`, which [`claim`]s it: one record
//! for each channel, at `refs/ouro/channels/<sense>` on the bundle's git remote, naming the computer
//! that has it. The push only goes through while the record is still the one the claimer read, so of
//! two computers that claim at once exactly one gets it. Every other copy's daemon then turns that
//! sense away, whoever started it. A channel with no record is anybody's, as before there were any.
//!
//! A copy that was away long enough for another to have taken its channels turns them away until it
//! has read the records again. One that ran all through an outage carries on, but for a channel the
//! others last heard was off here.
//!
//! Teams and Voice deliver to one address, which picks the computer, so several may run them on
//! purpose and none is turned away: their record only settles which of two that bring one at once
//! gets it, and says where it went. A2A never moves.

use super::{Copies, MINUTE, Note, Place, SILENT, lock, read_notes};
use ouro_sense_host::host::Refusal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub(super) const CHANNELS: &str = "refs/ouro/channels/";
/// Where [`claim`] reads the records, so it never meets the daemon's own read of them.
const CLAIMING: &str = "refs/ouro/claiming/";
/// The senses a computer collects messages for by itself.
const COLLECTED: [&str; 3] = ["telegram", "imessage", "mail"];
/// 20 min: Claude 12-24, as `ouro connect` waits before it takes a channel from a copy that went
/// quiet, since one on its own writes a note every 15 minutes; a guess.
const LATELY: u64 = 20 * MINUTE;

/// Which computer each channel's record names.
pub(super) type Owners = HashMap<String, Owner>;

#[derive(Clone)]
pub(super) struct Owner {
    machine: String,
    name: String,
}

impl Owner {
    /// From `<machine id> <when> <its name>`.
    fn read(words: &str) -> Option<(Self, u64)> {
        let mut words = words.splitn(3, ' ');
        let machine = words.next().filter(|m| !m.is_empty())?.into();
        let at_ms = words.next().and_then(|at| at.parse().ok()).unwrap_or(0);
        let name = words.next().unwrap_or_default().into();
        Some((Self { machine, name }, at_ms))
    }

    fn name(&self) -> String {
        match self.name.as_str() {
            "" => "another computer".into(),
            name => name.into(),
        }
    }
}

/// The senses whose record names `machine`.
pub(super) fn of<'a>(owners: &'a Owners, machine: &str) -> Vec<&'a str> {
    let its = owners.iter().filter(|(_, owner)| owner.machine == machine);
    let mut its: Vec<&str> = its.map(|(sense, _)| sense.as_str()).collect();
    its.sort_unstable();
    its
}

/// What became of a claim.
#[derive(Debug)]
pub enum Claim {
    Ours(Claimed),
    /// Another computer has it, by its name.
    Theirs(String),
}

/// A claim that went through, for [`give_back`].
#[derive(Debug)]
pub struct Claimed {
    sense: String,
    commit: String,
    /// The record it replaced; empty when there was none.
    before: String,
}

struct Record {
    commit: String,
    owner: Owner,
    at_ms: u64,
}

fn git(place: &Place, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    let never = AtomicBool::new(false);
    let limits = [super::GIT_LIMIT; 2];
    place.git(limits, &place.repo(), args, stdin, &never)
}

fn record(place: &Place, sense: &str) -> Result<Option<Record>, String> {
    let name = format!("{CLAIMING}{sense}");
    let format = "--format=%(objectname) %(contents:subject)";
    let said = git(place, &["for-each-ref", format, &name], None)?;
    let read = said.split_once(' ');
    Ok(read.and_then(|(commit, words)| {
        let (owner, at_ms) = Owner::read(words)?;
        let commit = commit.into();
        Some(Record {
            commit,
            owner,
            at_ms,
        })
    }))
}

fn fetch(place: &Place) -> Result<(), String> {
    let refs = format!("+{CHANNELS}*:{CLAIMING}*");
    let args = ["fetch", "-q", "--prune", "--no-tags", "--no-filter"];
    git(place, &[&args[..], &[&place.remote, &refs]].concat(), None).map(drop)
}

/// Takes the channel `sense` for this computer, unless another took it lately. The caller has
/// already seen that no other copy has it connected.
pub fn claim(place: &Place, sense: &str, now: u64) -> Result<Claim, String> {
    place.open()?;
    fetch(place)?;
    let before = record(place, sense)?;
    if let Some(theirs) = before.as_ref().filter(|r| r.owner.machine != place.machine) {
        let notes: Vec<Note> = read_notes(place).unwrap_or_default().0;
        // One that stopped since then has given it up.
        let stopped = notes.iter().any(|n| {
            n.machine == theirs.owner.machine
                && n.stopped
                && n.at_ms > theirs.at_ms
                && now.saturating_sub(n.at_ms) >= SILENT
        });
        if now.abs_diff(theirs.at_ms) < LATELY && !stopped {
            return Ok(Claim::Theirs(theirs.owner.name()));
        }
    }
    let before = before.map(|r| r.commit).unwrap_or_default();
    let tree = git(place, &["mktree"], Some(""))?;
    let name: Vec<&str> = place.name.split_whitespace().collect();
    let words = format!("{} {now} {}", place.machine, name.join(" "));
    let commit = git(place, &["commit-tree", &tree, "-F", "-"], Some(&words))?;
    if let Err(problem) = replace(place, sense, &before, &commit) {
        // Its answer can be lost after the remote took it.
        fetch(place).map_err(|_| problem.clone())?;
        match record(place, sense)? {
            Some(now) if now.commit == commit => {}
            Some(now) if now.commit != before && now.owner.machine != place.machine => {
                return Ok(Claim::Theirs(now.owner.name()));
            }
            _ => return Err(problem),
        }
    }
    // The daemon that starts next knows it at once; else its first read tells it.
    let _ = git(
        place,
        &["update-ref", &format!("{CHANNELS}{sense}"), &commit],
        None,
    );
    Ok(Claim::Ours(Claimed {
        sense: sense.into(),
        commit,
        before,
    }))
}

/// Undoes a claim whose channel was not set up after all, unless another computer has it by now.
pub fn give_back(place: &Place, claimed: &Claimed) -> Result<(), String> {
    let Claimed {
        sense,
        commit,
        before,
    } = claimed;
    replace(place, sense, commit, before)?;
    let here = format!("{CHANNELS}{sense}");
    let args = match before.as_str() {
        "" => vec!["update-ref", "-d", &here],
        before => vec!["update-ref", &here, before],
    };
    git(place, &args, None).map(drop)
}

/// Puts the record `new` in place of `old` on the remote, only while it still is `old`. Empty is
/// no record.
fn replace(place: &Place, sense: &str, old: &str, new: &str) -> Result<(), String> {
    let lease = format!("--force-with-lease={CHANNELS}{sense}:{old}");
    let to = format!("{new}:{CHANNELS}{sense}");
    git(place, &["push", "-q", &lease, &place.remote, &to], None).map(drop)
}

/// The records as this computer last read them.
pub(super) fn owners(place: &Place) -> Option<Owners> {
    let format = "--format=%(refname) %(contents:subject)";
    let said = git(place, &["for-each-ref", format, CHANNELS], None).ok()?;
    let one = |line: &str| {
        let (sense, words) = line.split_once(' ')?;
        let sense = sense.strip_prefix(CHANNELS)?.to_string();
        Some((sense, Owner::read(words)?.0))
    };
    Some(said.lines().filter_map(one).collect())
}

/// When this copy was last up, kept so the next start knows how long it was away.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Up {
    at_ms: u64,
    /// When its note last reached the others.
    noted_ms: u64,
    /// When it told them it stopped, or last read the records since. Zero once they have had time
    /// to hear that it is back.
    stopped_ms: u64,
    /// The collected senses it told them are off here, until they have had time to hear otherwise.
    #[serde(default)]
    off: HashMap<String, Off>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Off {
    /// When it told them, or last read the records since.
    at_ms: u64,
    /// When it first told them the sense is back.
    back_ms: Option<u64>,
}

impl Up {
    /// Whether another computer may have taken a channel since.
    fn was_away(&self, now: u64) -> bool {
        // One that never told anybody of itself has nobody who saw it go.
        self.noted_ms != 0
            && (self.stopped_ms != 0 && now.abs_diff(self.stopped_ms) >= SILENT
                || now.abs_diff(self.at_ms) >= SILENT && now.abs_diff(self.noted_ms) >= LATELY)
    }

    /// Whether another computer may have taken `sense` since it heard that it is off here.
    fn was_off(&self, sense: &str, now: u64) -> bool {
        let off = self.off.get(sense);
        off.is_some_and(|off| now.abs_diff(off.at_ms) >= SILENT)
    }

    /// Notes what a note made at `now` with `senses` connected says is off.
    fn tells(&mut self, senses: &[String], now: u64) {
        for sense in COLLECTED {
            if !senses.iter().any(|s| s == sense) {
                let off = self.off.entry(sense.into());
                off.or_insert(Off {
                    at_ms: now,
                    back_ms: None,
                })
                .back_ms = None;
            }
        }
    }
}

/// What a copy knows of who has which channel.
#[derive(Default)]
pub(super) struct Channels {
    owners: Owners,
    up: Up,
    /// It was away, and has not read the records since.
    unsure: bool,
    /// When this run first told the others it is up.
    back_ms: Option<u64>,
}

fn up_file(bundle: &Path) -> std::path::PathBuf {
    bundle.join("state/copies.up")
}

impl Channels {
    /// What this computer knew when it last ran.
    pub(super) fn at_start(place: &Place, now: u64) -> Self {
        let up = std::fs::read(up_file(&place.bundle)).ok();
        let up: Up = up
            .and_then(|up| serde_json::from_slice(&up).ok())
            .unwrap_or_default();
        let known = place.repo().join("HEAD").exists().then(|| owners(place));
        Self {
            owners: known.flatten().unwrap_or_default(),
            unsure: up.was_away(now),
            up,
            back_ms: None,
        }
    }
}

impl Copies {
    /// Notes that this copy is up, or that it stops now. One that was away says so only once it
    /// has read the records, so stopping before then leaves it as away as it was.
    pub(super) fn up(&self, stopped: bool) {
        let now = self.clock.now_ms();
        {
            let mut state = lock(&self.state);
            let noted_ms = state.channels.up.noted_ms.max(state.noted_ms);
            let back_ms = Some(state.noted_ms).filter(|ms| *ms != 0 && !stopped);
            let channels = &mut state.channels;
            channels.back_ms = channels.back_ms.or(back_ms);
            channels.unsure |= channels.up.was_away(now);
            if channels.unsure {
                return;
            }
            // An earlier stop stands until [`Copies::learn_owners`] clears it.
            let stopped_ms = match channels.up.stopped_ms {
                0 if stopped => now,
                before => before,
            };
            channels.up.at_ms = now;
            channels.up.noted_ms = noted_ms;
            channels.up.stopped_ms = stopped_ms;
        }
        self.save_up();
    }

    /// Notes, before the push, that the others are about to hear which senses are off here.
    /// Returns what stood before, for [`Copies::not_told`].
    pub(super) fn telling(&self, senses: &[String], now: u64) -> HashMap<String, Off> {
        let before = {
            let up = &mut lock(&self.state).channels.up;
            let before = up.off.clone();
            up.tells(senses, now);
            before
        };
        self.save_up();
        before
    }

    /// The others can now read that `senses` are connected here.
    pub(super) fn told(&self, senses: &[String], now: u64) {
        let mut state = lock(&self.state);
        for sense in senses {
            if let Some(off) = state.channels.up.off.get_mut(sense) {
                off.back_ms.get_or_insert(now);
            }
        }
    }

    /// The push failed, so the others heard nothing new.
    pub(super) fn not_told(&self, before: HashMap<String, Off>) {
        lock(&self.state).channels.up.off = before;
        self.save_up();
    }

    /// Reads the state only once it may write, so that no older one lands over a newer.
    fn save_up(&self) {
        let _saving = lock(&self.saving_up);
        let up = lock(&self.state).channels.up.clone();
        let file = up_file(&self.place.bundle);
        let new = file.with_extension("up.new");
        let text = serde_json::to_vec(&up).unwrap_or_default();
        let saved = std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, &file));
        if let Err(error) = saved {
            self.log.emit(
                ouro_core::telemetry::TelemetryEvent::new(
                    "copies",
                    "up_not_saved",
                    ouro_core::telemetry::Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", error.to_string()),
            );
        }
    }

    /// Takes in what `ouro connect` recorded here since the last read, while the remote is away.
    pub(super) fn recall_owners(&self) {
        if let Some(owners) = owners(&self.place) {
            lock(&self.state).channels.owners = owners;
        }
    }

    /// Takes in the records a read that began at `from` brought.
    pub(super) fn learn_owners(&self, from: u64) {
        let Some(owners) = owners(&self.place) else {
            return;
        };
        let now = self.clock.now_ms();
        let mut state = lock(&self.state);
        state.channels.owners = owners;
        // A read that this computer slept through may be as old as the sleep.
        if now.abs_diff(from) < SILENT {
            state.channels.unsure = false;
            // Another may claim by the stop until it reads the note that this one is back.
            let heard = (state.channels.back_ms).is_some_and(|b| from.saturating_sub(b) >= SILENT);
            let up = &mut state.channels.up;
            up.at_ms = now;
            up.stopped_ms = match up.stopped_ms {
                0 => 0,
                _ if heard => 0,
                _ => now,
            };
            up.off.retain(|_, off| {
                off.at_ms = now;
                let heard = |back: u64| from.saturating_sub(back) >= SILENT;
                !off.back_ms.is_some_and(heard)
            });
        }
    }

    pub(super) fn refusal(&self, sense: &str) -> Option<Refusal> {
        if !COLLECTED.contains(&sense) {
            return None;
        }
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let channels = &state.channels;
        let owner = channels.owners.get(sense);
        if let Some(owner) = owner
            && owner.machine != self.place.machine
        {
            return Some(Refusal::Has(owner.name()));
        }
        let up = &channels.up;
        // A channel with no record is not this computer's to lose.
        let was_off = owner.is_some() && up.was_off(sense, now);
        (channels.unsure || up.was_away(now) || was_off).then_some(Refusal::Unsure)
    }
}
