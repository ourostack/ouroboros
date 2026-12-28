//! The tip of a copy's ref must suffice even if its only reader missed the first note.
//! Keep the older records as one encrypted blob in that same commit. Git transfers it
//! once, not on every beat, and can discard it as soon as the note no longer needs it.

use super::{Copies, NOTE_WINDOW, Note, SILENT, Unread, key, lock, seal, unseal};
use ouro_arc::{ArcError, CarriedPromise, promise_changed_ms};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Promises {
    changed: Vec<CarriedPromise>,
    pub(super) earlier: Option<String>,
}

fn changes(
    all: Vec<CarriedPromise>,
    now: u64,
    full: bool,
) -> (Vec<CarriedPromise>, Vec<CarriedPromise>) {
    let since = now.saturating_sub(NOTE_WINDOW);
    all.into_iter()
        .partition(|p| full || promise_changed_ms(&p.body).is_none_or(|at| at >= since))
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) current: bool,
    pub(super) send_all: bool,
    sealed: Option<String>,
    loaded: HashSet<String>,
}

impl Copies {
    pub fn promises_current(&self) -> bool {
        let state = lock(&self.state);
        state.promises.current && self.clock.now_ms().saturating_sub(state.read_ms) < SILENT
    }

    pub(super) fn promises(&self, now: u64) -> Result<Promises, String> {
        let full = {
            let state = lock(&self.state);
            state.noted_ms == 0
                || state.promises.send_all
                || now.saturating_sub(state.noted_ms) >= NOTE_WINDOW
        };
        let all = self.store.promises_to_carry().map_err(|e| e.to_string())?;
        let (changed, older) = changes(all, now, full);
        let earlier = if older.is_empty() {
            None
        } else {
            let key = key(&self.place.bundle).ok_or("can't read the copies key")?;
            let cached = lock(&self.state).promises.sealed.take();
            let same =
                cached.filter(|s| unseal::<Vec<CarriedPromise>>(s, &key).as_ref() == Some(&older));
            let sealed = same
                .or_else(|| seal(&older, &key))
                .ok_or("can't seal old promises")?;
            let id = self.git(&["hash-object", "-w", "--stdin"], Some(&sealed))?;
            lock(&self.state).promises.sealed = Some(sealed);
            Some(id)
        };
        Ok(Promises { changed, earlier })
    }

    /// The older promises kept as blob `id`. `None` when they can't be opened.
    fn earlier(&self, id: &str) -> Result<Option<Vec<CarriedPromise>>, String> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let key = key(&self.place.bundle).ok_or("can't read the copies key")?;
        let sealed = self.git(&["cat-file", "blob", id], None)?;
        Ok(unseal(&sealed, &key))
    }

    /// Takes in what `notes` carry, and says whether that is all the other copies have. What
    /// can't be read is left out: it must not keep this copy from publishing, or the others would
    /// count it as gone. An error is worth another try before this copy's first note replaces
    /// the one it left.
    pub(super) fn take_promises(&self, notes: &[Note], unread: &Unread) -> Result<bool, String> {
        let now = self.clock.now_ms();
        let (first, loaded) = {
            let mut state = lock(&self.state);
            state.promises.send_all |= notes.iter().any(|n| {
                n.machine != self.place.machine
                    && state
                        .peers
                        .get(&n.machine)
                        .is_none_or(|peer| n.at_ms.saturating_sub(peer.note.at_ms) >= NOTE_WINDOW)
            });
            let first = state.noted_ms == 0;
            (first, state.promises.loaded.clone())
        };
        let mut skipped = Vec::new();
        if first && unread.iter().any(|(id, _)| id == &self.place.machine) {
            skipped
                .push("this machine's previous note: the copies key doesn't open it".to_string());
        }
        // As for the rest of the notes, a machine long gone is no reason to wait.
        let mut complete = !unread.iter().any(|(id, at)| {
            id != &self.place.machine && now.saturating_sub(*at) < super::FORGOTTEN
        });
        let mut next = HashSet::new();
        let mut records = Vec::new();
        for note in notes {
            // Before publishing, recover even our own previous ref into an empty store.
            if !first && note.machine == self.place.machine {
                continue;
            }
            let Some(promises) = &note.promises else {
                if note.machine != self.place.machine
                    && now.saturating_sub(note.at_ms) < super::FORGOTTEN
                {
                    complete = false;
                }
                continue;
            };
            if let Some(id) = &promises.earlier
                && !next.contains(id)
            {
                let own = note.machine == self.place.machine;
                let older = match loaded.contains(id) {
                    true => Ok(Some(Vec::new())),
                    false => self.earlier(id),
                };
                match older {
                    Ok(Some(older)) => {
                        next.insert(id.clone());
                        records.extend(older);
                    }
                    Err(why) if own => return Err(why),
                    failed => {
                        let why = failed.err().unwrap_or_else(|| "can't be opened".into());
                        skipped.push(format!("older promises from {}: {why}", note.name));
                        complete &= own || now.saturating_sub(note.at_ms) >= super::FORGOTTEN;
                    }
                }
            }
            records.extend_from_slice(&promises.changed);
        }
        let changed = self.store.take_promises(&records).or_else(|_| {
            let mut changed = false;
            for record in &records {
                match self.store.take_promises(std::slice::from_ref(record)) {
                    Ok(took) => changed |= took,
                    Err(e @ (ArcError::Sqlite(_) | ArcError::Io { .. })) => return Err(e),
                    Err(e) => {
                        skipped.push(format!("promise {}: {e}", record.id));
                        complete = false;
                        next.clear();
                    }
                }
            }
            Ok(changed)
        });
        if changed.map_err(|e| e.to_string())? {
            self.calls.promises_changed();
        }
        if !skipped.is_empty() {
            self.log.emit(
                TelemetryEvent::new("copies", "promises_skipped", Level::Warn, now)
                    .attr("message", skipped.join("; ")),
            );
        }
        lock(&self.state).promises.loaded = next;
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_window_includes_its_boundary_and_an_old_reader_ignores_it() {
        let at = 1_800_000_000_000;
        let one = |ms: u64| CarriedPromise {
            lane: ouro_arc::Lane::Outward,
            id: ms.to_string(),
            body: json!({"updatedAtMs":ms}),
            retired: false,
        };
        let all = vec![one(at - 1), one(at), one(at + 1)];
        let (changed, older) = changes(all.clone(), at + NOTE_WINDOW, false);
        assert_eq!(changed, all[1..]);
        assert_eq!(older, all[..1]);
        assert_eq!(changes(all.clone(), at + NOTE_WINDOW, true), (all, vec![]));

        #[derive(Deserialize)]
        struct Old {
            machine: String,
        }
        let mut value = json!({"machine":"studio","name":"studio","at_ms":at});
        let old: Note = serde_json::from_value(value.clone()).unwrap();
        assert!(old.promises.is_none());
        value["promises"] = json!(Promises {
            changed,
            earlier: None
        });
        assert_eq!(
            serde_json::from_value::<Old>(value).unwrap().machine,
            "studio"
        );
    }
}
