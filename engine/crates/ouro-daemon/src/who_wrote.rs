//! Who wrote, for a turn: their friend record, and the `friends` server's picture of the room. A
//! busy Mac takes seconds over the picture, so it is asked for while the other copies' notes are
//! read, and again only when something it came from has changed by the time the turn is told.

use crate::friends_living::{self, FRIENDS_SERVER};
use crate::hands::mcp_client::McpClientTools;
use crate::startup::timed;
use crate::{Daemon, TurnRequest};
use ouro_arc::parse_iso8601_utc_ms;
use ouro_core::Clock;
use ouro_core::telemetry::{EvidenceParts, Turn};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::SystemTime;

/// What a [`Lookup`] found.
pub(crate) struct Who {
    /// [`crate::build_friend_context`]'s line.
    pub(crate) record: Option<String>,
    /// What `perceive` answered about the room, and when it was asked.
    pub(crate) picture: Option<(Value, u64)>,
    spent: EvidenceParts,
}

impl Who {
    /// Whether the picture is there and says at `now_ms` what it said when it was asked for. What
    /// friends counts over the last hour, and what fades or runs out, it doesn't date.
    fn holds(&self, now_ms: u64) -> bool {
        let Some((picture, asked_ms)) = &self.picture else {
            return false;
        };
        // Clocks are told to the minute.
        asked_ms / MINUTE == now_ms / MINUTE && ages_hold(picture, *asked_ms, now_ms)
    }
}

const MINUTE: u64 = 60_000;
const DAY_S: i64 = 86_400;

/// Whether every age in `said` reads the same at `now_ms` as at `asked_ms`: friends tells it in
/// whole minutes, and after a day in days. A time that comes in between has passed by then.
fn ages_hold(said: &Value, asked_ms: u64, now_ms: u64) -> bool {
    let seconds = |ms: u64| i64::try_from(ms / 1_000).unwrap_or(i64::MAX);
    // Rounded up, because friends rounds ages to a second.
    let gone = seconds(now_ms.saturating_sub(asked_ms)) + 1;
    let same = |age: i64| {
        let unit = if age < DAY_S { 60 } else { DAY_S };
        age.div_euclid(unit) == age.saturating_add(gone).div_euclid(unit)
    };
    match said {
        Value::Object(fields) => fields.iter().all(|(name, value)| match value.as_i64() {
            Some(age) => name != "ageSeconds" || same(age),
            None => ages_hold(value, asked_ms, now_ms),
        }),
        Value::Array(items) => items.iter().all(|item| ages_hold(item, asked_ms, now_ms)),
        Value::String(text) => {
            parse_iso8601_utc_ms(text).map_or(true, |at| {
                // The parts of a second left out here can make it one less.
                let age = seconds(asked_ms) - seconds(at);
                same(age) && same(age - 1)
            })
        }
        _ => true,
    }
}

/// What an answer came from, besides the time. While it is the same, asking again says the same.
#[derive(PartialEq, Eq)]
struct From {
    /// [`McpClientTools::told_friends`]: wherever friends keeps what it was told.
    told: u64,
    /// The friend records and what friends keeps beside them, which a sync can change too.
    files: Vec<(PathBuf, Option<SystemTime>, u64)>,
}

fn files_in(dir: &Path, files: &mut Vec<(PathBuf, Option<SystemTime>, u64)>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // Through a link, to what is read.
        let Ok(now) = std::fs::metadata(&path) else {
            continue;
        };
        if now.is_dir() {
            files_in(&path, files);
        } else {
            files.push((path, now.modified().ok(), now.len()));
        }
    }
}

/// A [`Lookup`] on its way: what it goes by, and then what it found.
pub(crate) struct Ahead(Receiver<From>, Receiver<Who>);

/// Finds out who wrote the message of `req`.
pub(crate) struct Lookup {
    req: TurnRequest,
    agent: String,
    root: PathBuf,
    tools: Arc<McpClientTools>,
    clock: Arc<dyn Clock>,
}

impl Lookup {
    pub(crate) fn of(daemon: &Daemon, req: &TurnRequest) -> Self {
        // Without the message and its pictures, which can be large.
        let mut who = TurnRequest::new(&req.session, "");
        who.trust = req.trust;
        who.friend_id.clone_from(&req.friend_id);
        who.group.clone_from(&req.group);
        who.reply_to.clone_from(&req.reply_to);
        Self {
            req: who,
            agent: daemon.bundle().agent.name.clone(),
            root: daemon.bundle().root().to_path_buf(),
            tools: Arc::clone(&daemon.mcp_tools),
            clock: Arc::clone(&daemon.clock),
        }
    }

    /// Looks beside the turn, which takes what was found with [`Self::at_last`]. It tells friends
    /// nothing, because the turn may still not go ahead.
    pub(crate) fn ahead(self) -> Ahead {
        let ((tell_from, from), (tell, found)) = (channel(), channel());
        let (first, turn) = (ouro_sandbox::alike(), Turn::current());
        // If it can't start, the turn looks for itself.
        let _ = std::thread::Builder::new()
            .name("ouro-who-wrote".into())
            .spawn(move || {
                first();
                let _turn = Turn::enter(turn);
                let _ = tell_from.send(self.from());
                // friends has to hear of them before it is asked, so that waits for the turn.
                if self.roster().is_none() {
                    let _ = tell.send(self.look());
                }
            });
        Ahead(from, found)
    }

    /// What `ahead` found if it still holds, and otherwise what there is to find now.
    pub(crate) fn at_last(&self, ahead: Option<Ahead>, spent: &mut EvidenceParts) -> Who {
        let found = ahead.and_then(|ahead| self.still(&ahead));
        let who = found.unwrap_or_else(|| {
            timed(&mut spent.roster_ms, || self.tell_roster());
            self.look()
        });
        spent.sender_ms += who.spent.sender_ms;
        spent.picture_ms += who.spent.picture_ms;
        who
    }

    fn still(&self, Ahead(from, found): &Ahead) -> Option<Who> {
        if from.recv().ok()? != self.from() {
            return None;
        }
        match found.try_recv() {
            Ok(who) => Some(who).filter(|who| who.holds(self.clock.now_ms())),
            // One asked for only now would be as old by the time it is back, and come later.
            Err(_) => found.recv().ok(),
        }
    }

    fn from(&self) -> From {
        let mut files = Vec::new();
        files_in(&self.root.join("friends"), &mut files);
        files.sort();
        From {
            told: self.tools.told_friends(),
            files,
        }
    }

    /// The room to ask friends about. Its picture is part of the agent's own turns.
    fn room(&self) -> Option<String> {
        friends_living::room_of(&self.req).filter(|_| !self.req.trust.is_guest())
    }

    fn look(&self) -> Who {
        let mut spent = EvidenceParts::default();
        let friend = self.req.friend_id.as_deref().map(str::trim);
        let record = timed(&mut spent.sender_ms, || {
            let friend = friend.filter(|id| !id.is_empty())?;
            crate::build_friend_context(&self.root, friend)
        });
        // Before the call: read after a slow one, a refused message would seem newer than its refusal.
        let now_ms = self.clock.now_ms();
        let picture = self.room().and_then(|room| {
            let args = json!({ "room": room, "self": self.agent, "parts": true });
            let said = timed(&mut spent.picture_ms, || {
                self.tools.call(FRIENDS_SERVER, "perceive", args)
            });
            Some((said?.ok()?, now_ms))
        });
        Who {
            record,
            picture,
            spent,
        }
    }

    /// Everyone who is in the group the message came from, as friends is told of them.
    fn roster(&self) -> Option<Value> {
        let friends = BundleFriends::new(&self.root).records();
        friends_living::roster(&self.req, &self.room()?, &friends)
    }

    /// Tells friends the [`Self::roster`], so its picture has the people who haven't spoken. A
    /// friends from before 0.1.0-alpha.68 has no way to hear it without raising strangers' trust,
    /// so it isn't told.
    fn tell_roster(&self) {
        let Some(args) = self.roster() else {
            return;
        };
        let replaces = self.tools.listed_tools().iter().any(|tool| {
            tool.server == FRIENDS_SERVER
                && tool.name == "upsert_group"
                && tool.input_schema["properties"]
                    .get("replaceMembers")
                    .is_some()
        });
        if replaces {
            let _ = self.tools.call(FRIENDS_SERVER, "upsert_group", args);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_arc::format_iso8601_utc;

    const ASKED: u64 = 1_798_113_605_000;

    fn who(picture: Option<Value>) -> Who {
        Who {
            record: None,
            picture: picture.map(|said| (said, ASKED)),
            spent: EvidenceParts::default(),
        }
    }

    #[test]
    fn a_picture_holds_until_an_age_in_it_reads_differently() {
        let owed = |age: i64| who(Some(json!({"now": {"owed": [{"ageSeconds": age}]}})));
        assert!(owed(10).holds(ASKED + 5_000));
        assert!(!owed(56).holds(ASKED + 5_000), "just now, then 1m ago");
        assert!(owed(DAY_S + 56).holds(ASKED + 5_000), "1d ago");
        let seen = |at: u64| {
            let at = format_iso8601_utc(at);
            who(Some(
                json!({"whereabouts": [{"where": {"lastConfirmedAt": at}}]}),
            ))
        };
        assert!(seen(ASKED - 130_000).holds(ASKED + 5_000));
        assert!(!seen(ASKED - 177_000).holds(ASKED + 5_000), "2m, then 3m");
        assert!(!seen(ASKED - 59_100).holds(ASKED + 1_000), "59 s, then 1m");
        assert!(!seen(ASKED + 3_000).holds(ASKED + 5_000), "passed by then");
    }

    #[test]
    fn a_picture_from_another_minute_or_that_never_came_is_asked_for_again() {
        let hi = || who(Some(json!({"text": "hi"})));
        assert!(hi().holds(ASKED + 5_000));
        assert!(!hi().holds(ASKED + 60_000));
        assert!(!who(None).holds(ASKED));
    }
}
