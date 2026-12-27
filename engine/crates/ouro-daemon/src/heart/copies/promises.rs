//! Compare the lists without moving any promises. Only a fingerprint of the lane and id
//! and the open bit go in the encrypted note. Send a closure only while a peer still
//! has that promise open. Its absence alone doesn't mean that it was closed.

use super::*;
use crate::heart::obligations::PROMISE_KINDS;
use ouro_arc::lifecycle_open;

pub(super) type States = BTreeMap<String, bool>;

fn read(store: &ArcStore) -> ouro_arc::Result<States> {
    let mut states = States::new();
    for kind in PROMISE_KINDS {
        for record in store.list(kind)? {
            let key = Sha256::digest(format!("{kind}\0{}", record.id));
            states.insert(
                BASE64.encode(key),
                lifecycle_open(kind, &record.body) == Some(true),
            );
        }
    }
    Ok(states)
}

impl Copies {
    fn promise_states(&self, now: u64) -> Option<States> {
        read(&self.store)
            .inspect_err(|_| {
                self.log.emit(
                    TelemetryEvent::new("copies", "promises_unreadable", Level::Warn, now).attr(
                        "message",
                        "can't read local promises to compare with other copies",
                    ),
                );
            })
            .ok()
    }

    pub(super) fn promises_to_publish(&self, now: u64) -> Option<States> {
        let mut states = self.promise_states(now)?;
        let peers: Vec<_> = lock(&self.state)
            .peers
            .values()
            .filter(|p| p.alive(now))
            .filter_map(|p| p.promises.clone())
            .collect();
        states.retain(|id, open| *open || peers.iter().any(|s| s.get(id) == Some(&true)));
        Some(states)
    }

    /// Neither reading the store nor comparing the lists holds up routing.
    pub(crate) fn promise_gaps(&self) -> Vec<(String, String)> {
        let now = self.clock.now_ms();
        let notes = lock(&self.state).promise_notes(now);
        let local = std::cell::LazyCell::new(|| self.promise_states(now));
        notes
            .into_iter()
            .filter_map(|note| note.gap(|| local.as_ref()))
            .collect()
    }
}

struct Comparison {
    name: String,
    note: Result<Arc<States>, String>,
}

impl Comparison {
    fn gap<'a>(self, local: impl FnOnce() -> Option<&'a States>) -> Option<(String, String)> {
        let gap = match self.note {
            Err(why) => format!("can't tell whether promises match: {why}"),
            Ok(there) => match local() {
                None => "can't tell whether promises match: couldn't read the list here".into(),
                Some(here) => difference(here, &there)?,
            },
        };
        Some((self.name, gap))
    }
}

impl State {
    fn promise_notes(&self, now: u64) -> Vec<Comparison> {
        let mut notes = Vec::new();
        for (machine, _) in &self.unread {
            let name = self
                .peers
                .get(machine)
                .map_or("another copy", |p| &p.note.name);
            notes.push(Comparison {
                name: name.into(),
                note: Err("unreadable note".into()),
            });
        }
        for (machine, peer) in &self.peers {
            let note = &peer.note;
            let age = now.saturating_sub(peer.moved_ms.min(note.at_ms));
            if age >= FORGOTTEN || self.unread.iter().any(|(m, _)| m == machine) {
                continue;
            }
            let reading = if note.stopped {
                Err("that copy stopped".into())
            } else if note.at_ms > now {
                Err("its note is dated in the future".into())
            } else if age >= SILENT {
                Err(format!("last heard {} min ago", age / MINUTE))
            } else if now.saturating_sub(self.read_ms) >= SILENT {
                Err("notes out of reach".into())
            } else {
                peer.promises
                    .clone()
                    .ok_or_else(|| "its note doesn't list them".into())
            };
            notes.push(Comparison {
                name: note.name.clone(),
                note: reading,
            });
        }
        notes
    }
}

fn difference(here: &States, there: &States) -> Option<String> {
    let (mut missing, mut closed_here, mut closed_there) = (0, 0, 0);
    for (id, open) in there {
        match (here.get(id), open) {
            (None, true) => missing += 1,
            (Some(false), true) => closed_here += 1,
            (Some(true), false) => closed_there += 1,
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if missing > 0 {
        let noun = if missing == 1 { "promise" } else { "promises" };
        parts.push(format!("{missing} open {noun} missing here"));
    }
    if closed_here > 0 {
        parts.push(format!("{closed_here} open there but closed here"));
    }
    if closed_there > 0 {
        parts.push(format!("{closed_there} open here but closed there"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_or_unreadable_note_never_means_agreement() -> serde_json::Result<()> {
        let mut note: Note = serde_json::from_value(json!({
            "machine": "m", "name": "studio", "at_ms": SILENT
        }))?;
        let mut state = State {
            read_ms: SILENT,
            ..State::default()
        };
        let empty = States::new();
        let gaps = |state: &State| {
            state
                .promise_notes(SILENT)
                .into_iter()
                .filter_map(|note| note.gap(|| Some(&empty)))
                .collect::<Vec<_>>()
        };
        state
            .peers
            .insert("m".into(), Peer::new(note.clone(), SILENT, None));
        assert!(gaps(&state)[0].1.contains("can't tell"));
        note.promises = Some(empty.clone());
        state
            .peers
            .insert("m".into(), Peer::new(note, SILENT, None));
        assert!(gaps(&state).is_empty());
        state.read_ms = 0;
        assert!(gaps(&state)[0].1.contains("out of reach"));
        state.read_ms = SILENT;
        assert!(state.promise_notes(SILENT).into_iter().any(|n| {
            n.gap(|| None)
                .is_some_and(|(_, gap)| gap.contains("couldn't read"))
        }));
        state.unread.push(("m".into(), SILENT));
        assert_eq!(gaps(&state).len(), 1);
        assert!(gaps(&state)[0].1.contains("unreadable"));
        Ok(())
    }

    #[test]
    fn absence_is_not_a_closure_and_unrelated_closures_are_quiet() {
        let here = States::from([("only here".into(), true)]);
        let mut there = States::from([("old".into(), false)]);
        assert_eq!(difference(&here, &there), None);
        there.insert("only there".into(), true);
        assert_eq!(
            difference(&here, &there).as_deref(),
            Some("1 open promise missing here")
        );
    }
}
