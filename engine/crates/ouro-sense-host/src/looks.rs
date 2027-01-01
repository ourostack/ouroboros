//! What this host's waiting threads have looked at, for tests that move the clock by hand.
//!
//! A held message, an answer held back, a chat that asks for its place and a booked replay each
//! wait on a thread that looks again every so often in real time, whatever the host's clock says.
//! A test that moves its clock must know that they have looked since: looks are numbered as they
//! begin, and [`crate::host::Host::behind`] lists who has ended none begun after a given one.

use crate::link::lock;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Who looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Looker {
    /// The thread that judges the held messages.
    Held,
    /// The thread that looks for replays that are due.
    Replays,
    /// The turn of this chat.
    Chat(String),
    /// A worker that settles what the turn with this key leaves, after the chat let go of it. It
    /// never ends a look: it is behind until it is done.
    Settles(String),
}

#[derive(Default)]
pub(crate) struct Looks(Mutex<State>);

#[derive(Default)]
struct State {
    /// How many looks have begun, which is the number of the last one.
    begun: u64,
    /// The last look that had begun when a message was held: it may have missed that one.
    held_during: u64,
    lookers: u64,
    /// Who looks now, each with the number of its last look that ended.
    ended: HashMap<u64, (Looker, u64)>,
}

impl Looks {
    /// From here on `who` is behind until it ends a look, and is done once this is dropped.
    pub(crate) fn join(self: &Arc<Self>, who: Looker) -> Looking {
        let mut state = lock(&self.0);
        state.lookers += 1;
        let id = state.lookers;
        state.ended.insert(id, (who, 0));
        Looking {
            looks: Arc::clone(self),
            id,
        }
    }

    pub(crate) fn begun(&self) -> u64 {
        lock(&self.0).begun
    }

    /// Notes that a message was held just now, which a look under way may not see.
    pub(crate) fn held_one(&self) {
        let mut state = lock(&self.0);
        state.held_during = state.begun;
    }

    /// Each that looks now, and whether it has ended a look that began after look `since`.
    pub(crate) fn since(&self, since: u64) -> Vec<(Looker, bool)> {
        let state = lock(&self.0);
        let looked = |(who, ended): &(Looker, u64)| {
            let after = match who {
                Looker::Held => since.max(state.held_during),
                Looker::Replays | Looker::Chat(_) | Looker::Settles(_) => since,
            };
            (who.clone(), *ended > after)
        };
        state.ended.values().map(looked).collect()
    }
}

/// One that looks again and again, until this is dropped.
pub(crate) struct Looking {
    looks: Arc<Looks>,
    id: u64,
}

impl Looking {
    /// Begins a look, and returns its number for [`Self::end`].
    pub(crate) fn begin(&self) -> u64 {
        let mut state = lock(&self.looks.0);
        state.begun += 1;
        state.begun
    }

    /// Ends look `number`: what it saw has been acted on.
    pub(crate) fn end(&self, number: u64) {
        if let Some((_, ended)) = lock(&self.looks.0).ended.get_mut(&self.id) {
            *ended = number;
        }
    }
}

impl Drop for Looking {
    fn drop(&mut self) {
        lock(&self.looks.0).ended.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(looks: &Looks, since: u64) -> Vec<bool> {
        looks.since(since).into_iter().map(|(_, up)| up).collect()
    }

    #[test]
    fn only_a_whole_look_since_then_counts() {
        let looks = Arc::new(Looks::default());
        let judge = looks.join(Looker::Held);
        let early = judge.begin();
        let moved = looks.begun();
        judge.end(early);
        assert_eq!(
            held(&looks, moved),
            [false],
            "it began before the clock moved"
        );
        let late = judge.begin();
        assert_eq!(held(&looks, moved), [false], "it is still looking");
        judge.end(late);
        assert_eq!(held(&looks, moved), [true]);
        drop(judge);
        assert!(looks.since(moved).is_empty());
    }

    #[test]
    fn a_message_held_during_a_look_waits_for_the_next_one() {
        let looks = Arc::new(Looks::default());
        let judge = looks.join(Looker::Held);
        let moved = looks.begun();
        let look = judge.begin();
        looks.held_one();
        judge.end(look);
        assert_eq!(held(&looks, moved), [false]);
        let look = judge.begin();
        judge.end(look);
        assert_eq!(held(&looks, moved), [true]);
    }

    #[test]
    fn one_looker_never_speaks_for_another() {
        let looks = Arc::new(Looks::default());
        let (first, _second) = (looks.join(Looker::Held), looks.join(Looker::Held));
        let moved = looks.begun();
        first.end(first.begin());
        let mut up = held(&looks, moved);
        up.sort_unstable();
        assert_eq!(up, [false, true]);
    }
}
