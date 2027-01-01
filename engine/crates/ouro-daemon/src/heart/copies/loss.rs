//! Silence is a reason to ask, never to end work. Only the Family tool makes a
//! declaration. The copies carry it in their encrypted notes, even after a return.

use super::{
    Copies, GIT_LIMIT, Note, Place, SILENT, git_in, is_home, key, lock, monitors, read_notes,
    run_until, unseal,
};
use crate::Daemon;
use ouro_arc::{ArcStore, MachineWork, TASK_PAUSED, UNKNOWN_MACHINE};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

pub const WAITING: &str = "waiting_for_machine";
/// Whether work waits for another machine couldn't be found out.
pub const UNCHECKED: &str = "machine_work_unchecked";
const UNKNOWN: &str = "machine unknown";

fn label(id: &str) -> &str {
    if id == UNKNOWN_MACHINE { UNKNOWN } else { id }
}

#[derive(Default)]
struct Group {
    name: String,
    ago: Option<u64>,
    heard: bool,
    watches: BTreeMap<String, Orphan>,
    turns: Vec<String>,
}

#[derive(Serialize)]
struct Orphan {
    what: String,
    /// It was held on purpose, so think before starting it again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    paused: bool,
    turns: BTreeSet<String>,
    restart: Value,
    #[serde(skip)]
    remote_only: bool,
    #[serde(skip)]
    expires_at_ms: Option<u64>,
}

impl Group {
    fn include(&mut self, work: &MachineWork) {
        for watch in &work.watches {
            self.watches.insert(
                watch.task.id.clone(),
                Orphan {
                    what: watch.task.prompt.clone(),
                    paused: watch.task.status == TASK_PAUSED,
                    turns: watch.turns.iter().cloned().collect(),
                    restart: monitors::restart(&watch.task, &watch.monitor),
                    remote_only: false,
                    expires_at_ms: Some(watch.monitor.expires_at_ms),
                },
            );
        }
        self.turns.extend_from_slice(&work.turns);
    }

    fn empty(&self) -> bool {
        self.watches.is_empty() && self.turns.is_empty()
    }
}

/// The backup may predate the last note, or vice versa. Keep each watch once,
/// with its own occurrence keys, never by matching counts or similar titles.
fn groups(
    store: &ArcStore,
    copies: Option<&Copies>,
    doctor: Option<&Daemon>,
    now: u64,
) -> ouro_arc::Result<BTreeMap<String, Group>> {
    let here = doctor
        .and_then(|d| {
            d.machine
                .clone()
                .or_else(ouro_core::turn::read_local_machine_id)
        })
        .or_else(|| store.machine());
    let mut groups = BTreeMap::<String, Group>::new();
    let local = store.machine_work()?;
    for (id, work) in &local {
        if Some(id) != here.as_ref() {
            groups.entry(id.clone()).or_default().include(work);
        }
    }
    let losses = store.machine_losses()?;
    for id in losses.keys().filter(|id| Some(*id) != here.as_ref()) {
        groups.entry(id.clone()).or_default();
    }
    let mut cancelled = super::cancels::ids(store)?;
    if let Some(copies) = copies {
        cancelled.extend(copies.cancelled_unheard());
    }
    let mut include = |note: &Note, moved: u64| {
        if Some(&note.machine) == here.as_ref() {
            return;
        }
        let group = groups.entry(note.machine.clone()).or_default();
        group.name.clone_from(&note.name);
        group.ago = Some(now.saturating_sub(moved));
        group.heard = !note.stopped && now.saturating_sub(moved) < SILENT;
        let Some(ids) = &note.watches else { return };
        if let Some(work) = local.get(&note.machine) {
            for watch in &work.watches {
                let made = watch.task.created_at_ms.unwrap_or_default();
                if !ids.contains(&watch.task.id) && note.at_ms > made.saturating_add(super::BEAT) {
                    group.watches.remove(&watch.task.id);
                }
            }
        }
        for id in ids {
            let watch = note.watching.iter().find(|w| w.id == *id);
            let made = watch.and_then(|w| w.created_at_ms).unwrap_or(note.at_ms);
            if cancelled.contains(id) {
                continue;
            }
            if losses.get(&note.machine).is_some_and(|at| made < *at) || made >= now {
                continue;
            }
            let session = format!("scheduled:{id}");
            let orphan = group.watches.entry(id.clone()).or_insert_with(|| Orphan {
                what: watch.map_or(id, |w| &w.what).clone(),
                paused: watch.is_some_and(|w| w.paused),
                turns: BTreeSet::new(),
                restart: watch.map(|w| &w.restart).filter(|v| !v.is_null()).cloned()
                    .unwrap_or_else(|| json!("Older copy: check the original condition, then use shell with wake_on or schedule_task with on_event.")),
                remote_only: true,
                expires_at_ms: watch.and_then(|w| w.ends_at_ms.or(w.expires_at_ms)),
            });
            // The backup may be from before the pause.
            orphan.paused |= watch.is_some_and(|w| w.paused);
            for turn in note
                .turns
                .iter()
                .filter(|t| t.chat == session && matches!(t.state.as_str(), "running" | "queued"))
            {
                orphan.turns.insert(turn.key.clone());
            }
        }
    };
    if let Some(copies) = copies {
        for peer in lock(&copies.state).peers.values() {
            include(&peer.note, peer.moved_ms);
        }
    } else if let Some(place) = doctor.and_then(|d| Place::of(d.bundle().root()))
        && let Some((notes, _)) = read_notes(&place)
    {
        for note in &notes {
            include(note, note.at_ms);
        }
    }
    Ok(groups)
}

pub(crate) fn diagnostics(daemon: &Daemon) -> ouro_arc::Result<Vec<Diagnostic>> {
    let Some(store) = daemon.report_store()? else {
        return Ok(Vec::new());
    };
    let now = daemon.clock().now_ms();
    let groups = groups(&store, daemon.copies(), Some(daemon), now)?;
    let mut out = Vec::new();
    for (id, mut group) in groups {
        // The task list calls an expired watch on a silent machine `ended`, but its cut-off
        // turn still waits.
        group
            .watches
            .retain(|_, w| !w.turns.is_empty() || w.expires_at_ms.is_none_or(|at| now < at));
        if group.heard || group.empty() {
            continue;
        }
        let machine = label(&id);
        let cancel = if group.watches.is_empty() {
            ""
        } else {
            "If a watch is no longer wanted, cancel it: `cancel_scheduled_task` with its id. "
        };
        // Its name goes in the advice: doctor tells a problem from another by the message, and a
        // name that is only sometimes known would make it a new one.
        let named = if group.name.is_empty() {
            "it"
        } else {
            &group.name
        };
        let mut items = Vec::new();
        for (id, watch) in group.watches {
            let mut what = format!("watch `{id}`");
            for turn in watch.turns {
                what.push_str(&format!(" with turn `{turn}`"));
            }
            items.push(what);
        }
        items.extend(group.turns.iter().map(|key| format!("turn `{key}`")));
        out.push(Diagnostic::new(
            Severity::Error, WAITING,
            daemon.redactor().redact(&format!("Waiting for {machine}: {}", items.join("; "))),
            RepairActor::HumanChoice,
            format!("Reconnect {named}. {cancel}Only if permanently lost, ask in a Family turn: `declare_machine_lost` with machine `{machine}`. Silence alone does not mean it is lost"),
        ));
    }
    Ok(out)
}

pub(crate) fn declare(
    store: &ArcStore,
    copies: Option<&Copies>,
    machine: &str,
    now: u64,
) -> Result<Value, String> {
    let groups = groups(store, copies, None, now).map_err(|e| e.to_string())?;
    let options = groups
        .keys()
        .map(|id| label(id))
        .collect::<Vec<_>>()
        .join(", ");
    let mut matches = groups.into_iter().filter(|(id, group)| {
        machine == label(id) || !group.name.is_empty() && is_home(machine, id, &group.name)
    });
    let Some((id, group)) = matches.next() else {
        return Err(format!(
            "Nothing declared: no other machine `{machine}`. Use a machine id from doctor or one of: {options}"
        ));
    };
    if matches.next().is_some() {
        return Err(format!(
            "Nothing declared: more than one machine answers to `{machine}`. Use an id: {options}"
        ));
    }
    let previous = store.machine_losses().map_err(|e| e.to_string())?;
    let before = previous
        .get(&id)
        .copied()
        .filter(|at| {
            // Heard from since, it had come back: this is a new loss, work or not.
            let back = group.ago.is_some_and(|ago| now.saturating_sub(ago) > *at);
            group.empty() && !back
        })
        .unwrap_or(now);
    let ended = store
        .apply_machine_losses(BTreeMap::from([(id.clone(), before)]))
        .map_err(|e| e.to_string())?;
    let mut result = Group::default();
    if let Some(work) = ended.get(&id) {
        result.include(work);
    }
    // Its last note may say that one in the backup had finished: nothing to start again.
    result
        .watches
        .retain(|key, _| group.watches.contains_key(key));
    for (key, watch) in group.watches {
        if watch.remote_only {
            result.watches.insert(key, watch);
        } else if let Some(local) = result.watches.get_mut(&key) {
            local.turns.extend(watch.turns);
            local.paused |= watch.paused;
        }
    }
    let mut warnings = vec![match group.ago {
        Some(ms) => format!("{} was last heard {} seconds ago.", label(&id), ms / 1_000),
        None => format!("{}: last contact unknown.", label(&id)),
    }];
    warnings.push("If it is running but cut off, its old watches carry on until it reconnects, so one you restart can act twice.".into());
    if before != now {
        warnings.push("It was already declared lost and has told of no new work since, so nothing changed. If it came back unheard, declare it again once doctor names its work.".into());
    }
    if id == UNKNOWN_MACHINE {
        warnings.push(
            "Only this backup's unknown group was changed; there is no machine id to notify."
                .into(),
        );
    }
    if copies.is_none() {
        warnings.push("If that machine is ever started again, it will not know.".into());
    } else if let Some(copies) = copies.filter(|_| id != UNKNOWN_MACHINE) {
        if let Some(peer) = lock(&copies.state).peers.get_mut(&id) {
            peer.note.drop_old_watches(before);
        }
        if let Err(error) = copies.publish(false) {
            copies.kick();
            warnings.push(format!("Saved here, but other copies have not been told: {error}. Check the Git remote; publishing will retry."));
        }
    }
    Ok(json!({
        "contact_and_warnings": warnings, "machine":label(&id), "work_before_ms":before,
        "ended_watches":result.watches, "ended_turns":result.turns,
        "next":"Nothing was restarted. Check the condition and directory before using each restart input on this machine. One marked `paused` had been stopped on purpose.",
    }))
}

impl Note {
    /// Do not put a watch back on the board from a stale note about a lost machine.
    pub(super) fn drop_old_watches(&mut self, before: u64) {
        self.command_watches
            .retain(|w| w.task.created_at_ms.unwrap_or(self.at_ms) >= before);
        self.watching
            .retain(|w| w.created_at_ms.unwrap_or(self.at_ms) >= before);
        if let Some(ids) = &mut self.watches {
            // An older build says what its watches are for without their ids.
            ids.retain(|id| {
                let mut told = self.watching.iter();
                told.any(|w| w.id == *id || w.id.is_empty())
            });
        }
    }
}

impl Copies {
    pub(super) fn learn_losses(&self, notes: &[Note]) -> ouro_arc::Result<BTreeMap<String, u64>> {
        let mut known = self.store.machine_losses()?;
        let mut incoming = BTreeMap::<String, u64>::new();
        for (id, at) in notes.iter().flat_map(|n| &n.losses) {
            if id == UNKNOWN_MACHINE || known.get(id).is_some_and(|old| old >= at) {
                continue;
            }
            let before = incoming.entry(id.clone()).or_default();
            *before = (*before).max(*at);
        }
        if incoming.is_empty() {
            return Ok(known);
        }
        known.extend(incoming.clone());
        let _scan = monitors::scanning();
        let ended = self.store.apply_machine_losses(incoming)?;
        for (id, work) in ended {
            if id == self.place.machine
                && let Some(daemon) = self.calls.daemon()
            {
                let own = daemon.steering.own();
                for turn in own.values() {
                    if turn
                        .inbound_key
                        .as_ref()
                        .is_some_and(|key| work.turns.contains(key))
                    {
                        turn.token.cancel();
                    }
                }
                for watch in &work.watches {
                    if let Some(turn) = own.get(&format!("scheduled:{}", watch.task.id)) {
                        turn.token.cancel();
                    }
                }
            }
            self.log.emit(
                TelemetryEvent::new("copies", "lost_machine_work_stopped", Level::Warn, self.clock.now_ms())
                    .attr("machine", label(&id))
                    .attr("watches", work.watches.iter().map(|w| json!({"id":w.task.id,"turns":w.turns})).collect::<Vec<_>>())
                    .attr("turns", work.turns)
                    .attr("message", "Stopped old work after a Family declaration of permanent loss. No watch was restarted."),
            );
        }
        Ok(known)
    }
}

impl Place {
    /// The last note this copy's daemon wrote since `since_ms`: when, whether it is out (`sent`)
    /// and what it says about Teams. `null` when it wrote none this build can read, or said there
    /// that it stops.
    ///
    /// A note is a commit before it is pushed, so one that isn't out is here with no ref to it,
    /// among those of the other copies that newer ones replaced.
    pub fn own_note(&self, since_ms: u64) -> Value {
        self.find_own_note(since_ms).unwrap_or(Value::Null)
    }

    fn find_own_note(&self, since_ms: u64) -> Option<Value> {
        let git = |args: &[&str], stdin: &str| {
            let mut c = git_in(&self.repo());
            c.arg("--git-dir=.").args(args);
            run_until(c, Some(stdin), GIT_LIMIT, &AtomicBool::new(false)).ok()
        };
        let show = |format: &str, commits: &[&str]| {
            // Without one named, git would show `HEAD`.
            if commits.is_empty() {
                return Some(String::new());
            }
            let format = format!("--format={format}");
            let args = ["log", "--no-walk=unsorted", "--stdin", &format];
            git(&args, &(commits.join("\n") + "\n"))
        };
        let all = [
            "cat-file",
            "--batch-all-objects",
            "--unordered",
            "--batch-check=%(objecttype) %(objectname)",
        ];
        let all = git(&all, "")?;
        let commits: Vec<&str> = (all.lines())
            .filter_map(|line| line.strip_prefix("commit "))
            .collect();
        let dated = show("%ct %H", &commits)?;
        let recent: Vec<&str> = (dated.lines())
            .filter_map(|line| line.split_once(' '))
            .filter(|(at, _)| at.parse().is_ok_and(|at: u64| at >= since_ms / 1_000))
            .map(|(_, commit)| commit)
            .collect();
        let key = key(&self.bundle)?;
        let texts = show("%s", &recent)?;
        let own = (texts.lines())
            .filter_map(|text| unseal::<Note>(text, &key))
            .filter(|note| note.machine == self.machine && note.at_ms >= since_ms)
            .max_by_key(|note| (note.at_ms, note.stopped))
            .filter(|note| !note.stopped)?;
        let (out, _) = read_notes(self)?;
        let sent = (out.iter()).any(|n| n.machine == self.machine && n.at_ms == own.at_ms);
        Some(json!({"at_ms": own.at_ms, "sent": sent, "teams": own.teams}))
    }
}
