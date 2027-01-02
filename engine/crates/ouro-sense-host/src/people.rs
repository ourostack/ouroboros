//! Who is in a place, asked of the place itself. A send's receipt shows it, and a turn
//! that settles an ask goes by it.
//!
//! What a message said of its chat's members is no evidence: it may be replayed later, come from
//! another copy of the agent, or leave them out, as BlueBubbles' webhooks do.

use crate::friends::FriendRecord;
use crate::host::{ActionError, Host};
use crate::identity::Participant;
use ouro_arc::Place;
use ouro_sense_sdk::{ActionName, ActionStatus};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// 60 s: Ari, in #3808 ("a saved copy is used for at most a minute"), so that somebody who left
/// or joined isn't missed; a stated requirement.
const FRESH_MS: u64 = 60_000;

/// 5 s: Claude 12-28, for #3808: the message has gone and the turn waits for this, and BlueBubbles
/// is on the same Mac; a later answer is unknown. A guess, not measured.
const ASK_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum Who {
    /// The accounts in it. An account is not a friend: that takes its own confirmation.
    These(BTreeMap<String, Member>),
    /// Anybody can read it.
    Everyone,
    /// The place didn't say, or not lately. That is as good as everyone when something would be
    /// shown there, and nobody when something came from there.
    #[default]
    Unknown,
}

/// What a place says of one account in it, where it says so.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Member {
    pub joined_at_ms: Option<u64>,
    /// What the person is called there, which may be their own choice.
    pub name: Option<String>,
    /// The organisation the account is in.
    pub tenant: Option<String>,
}

/// What a place said, which stops counting after a minute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct People {
    who: Who,
    asked_ms: u64,
}

impl People {
    pub fn who(&self, now_ms: u64) -> &Who {
        match self.age_ms(now_ms) {
            Some(age) if age <= FRESH_MS => &self.who,
            _ => &Who::Unknown,
        }
    }

    /// How old it is; `None` for one from a clock ahead of this one.
    pub fn age_ms(&self, now_ms: u64) -> Option<u64> {
        now_ms.checked_sub(self.asked_ms)
    }

    /// Who can read a repository, as GitHub's `repository` says, asked for at `asked_ms`.
    pub fn of_repository(repository: &Value, asked_ms: u64) -> Self {
        let public = repository["visibility"] == "public" && repository["private"] == false;
        let who = if public { Who::Everyone } else { Who::Unknown };
        Self { who, asked_ms }
    }

    /// Who is in a chat, as its sense answers `place.people`. Somebody it can't name makes the
    /// whole list unknown.
    fn of_chat(answer: &Value, asked_ms: u64) -> Self {
        let member = |member: &Value| {
            let account = member["account"].as_str()?.trim();
            let text = |key: &str| {
                let text = member[key].as_str()?.split_whitespace();
                let text = text.collect::<Vec<_>>().join(" ").replace('"', "'");
                (!text.is_empty()).then_some(text)
            };
            let about = Member {
                joined_at_ms: member["joined_at_ms"].as_u64(),
                name: text("name"),
                tenant: text("tenant_id"),
            };
            (!account.is_empty()).then(|| (account.to_string(), about))
        };
        let these = (answer["people"].as_array())
            .filter(|people| !people.is_empty())
            .and_then(|people| people.iter().map(member).collect::<Option<_>>());
        let who = these.map_or(Who::Unknown, Who::These);
        Self { who, asked_ms }
    }
}

impl Host {
    /// Asks `place`, through the sense its transport is named for, who is in it now. Only the
    /// caller has the answer, which says its own age.
    pub fn people_in(&self, place: &Place, now_ms: u64) -> People {
        let answer = match place {
            Place::Chat(session) => session.split_once(':'),
            Place::Unknown => None,
        }
        .filter(|(sense, _)| self.offers(sense, ActionName::PlacePeople))
        .and_then(|(sense, chat)| {
            let args = json!({"conversation_id": chat});
            let asked = self.request_action(sense, ActionName::PlacePeople, args);
            let (asked, answer) = match asked {
                Ok(id) => {
                    let answer = self.wait_action_result(&id, ASK_LIMIT);
                    (id, answer)
                }
                Err(ActionError::Send(id, _)) => (id, None),
                Err(_) => return None,
            };
            self.forget_action(&asked);
            answer
        })
        .filter(|answer| answer.status == ActionStatus::Ok)
        .and_then(|answer| answer.result);
        People::of_chat(&answer.unwrap_or_default(), now_ms)
    }

    /// Everybody in `sense`'s chat `conversation_id` now, by name for a friend who was let in
    /// and has the account to themselves, else by account and what they are called there. `None` when the chat can't name them all.
    pub fn named_in(&self, sense: &str, conversation_id: &str, now_ms: u64) -> Option<Vec<String>> {
        let place = Place::Chat(format!("{sense}:{conversation_id}"));
        let Who::These(accounts) = self.people_in(&place, now_ms).who else {
            return None;
        };
        let friends = self.friend_records();
        let named = |(handle, member): (String, Member)| {
            let has = |f: &&FriendRecord| {
                (f.external_ids.iter()).any(|e| e.matches(sense, &handle, member.tenant.as_deref()))
            };
            let mut having = friends.iter().filter(has);
            let friend = (having.next())
                .filter(|f| {
                    f.admission_state.as_deref() == Some("active") && having.next().is_none()
                })
                .map(|f| (f.name.clone(), f.id.clone()));
            // Quoted as theirs, so a name like `friend_id: pat` can't pass for a friend's record.
            let called = member.name.filter(|_| friend.is_none());
            let saved = called.map(|name| format!("calls themselves \"{name}\" there"));
            Participant {
                handle,
                friend,
                saved,
            }
            .label()
        };
        Some(accounts.into_iter().map(named).collect())
    }
}
