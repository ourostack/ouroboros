//! The tip of a copy's ref must suffice even if its only reader missed the first note.
//! Keep the older records as one encrypted blob in that same commit. Git transfers it
//! once, not on every beat, and can discard it as soon as the note no longer needs it.

use super::{Copies, NOTE_WINDOW, Note, SILENT, Unread, key, lock, seal, unseal};
use ouro_arc::{CarriedPromise, promise_changed_ms};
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
        if first && unread.iter().any(|(id, _)| id == &self.place.machine) {
            return Err("can't recover this machine's previous note; check the copies key".into());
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
                && next.insert(id.clone())
                && !loaded.contains(id)
            {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("invalid promise snapshot id".into());
                }
                let key = key(&self.place.bundle).ok_or("can't read the copies key")?;
                let sealed = self.git(&["cat-file", "blob", id], None)?;
                let older: Vec<CarriedPromise> =
                    unseal(&sealed, &key).ok_or("can't open old promises")?;
                records.extend(older);
            }
            records.extend_from_slice(&promises.changed);
        }
        if self
            .store
            .take_promises(&records)
            .map_err(|e| e.to_string())?
        {
            self.calls.promises_changed();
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
