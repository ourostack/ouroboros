//! Somebody a friend brings into a group: who may vouch for them, and the one line a stranger gets.
//!
//! A friend vouches by adding them to the group, which the sense reports (`added_by`), or by saying
//! they're with them, which the agent keeps with [`Host::vouch`]. Either holds while the friend is
//! in the group too and is still a friend, makes the other an acquaintance there, and never counts
//! in a direct chat. What somebody says about who they are is never asked.

use super::*;
use crate::friends::{FriendRecord, reachable_address, same_address};
use std::collections::BTreeSet;

const KIND_VOUCHES: &str = "vouches";

/// A friend's word for somebody, as it is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Vouch {
    transport: String,
    address: String,
    /// The friend record of whoever gave it.
    by: String,
    /// The chats it was given in.
    chats: BTreeSet<String>,
    at_ms: u64,
}

/// What came of [`Host::vouch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vouched {
    pub address: String,
    /// The friend whose word it is.
    pub by: String,
    /// It holds only in the chat it was given in, because nothing says who is in the others.
    pub only_here: bool,
}

/// The same person's address, however it is written.
fn same_person(transport: &str, a: &str, b: &str) -> bool {
    a == b || (transport == "imessage" && same_address(a, b))
}

fn digest(of: &Value) -> String {
    format!("{:x}", Sha256::digest(of.to_string()))
}

/// A friend whose word counts.
fn may_speak_for(f: &FriendRecord) -> bool {
    !f.revoked() && f.standing() >= Trust::Friend
}

impl Host {
    /// Whether the connected sense could say that whoever sent `p` belongs.
    pub(super) fn sense_may_vouch(&self, sense_id: &str, p: &InboundParams) -> bool {
        self.offers(sense_id, ActionName::PersonVouch) && self.could_be_brought(p)
    }

    /// Whether there is anything to ask the sense about whoever sent `p`. Messages only knows who
    /// was added to a group, so there it takes a group with a friend in it, as far as its members
    /// are known.
    pub(super) fn could_be_brought(&self, p: &InboundParams) -> bool {
        if p.transport != "imessage" {
            return true;
        }
        let members = identity::handles(&p.transport_meta);
        identity::is_group(&p.transport, &p.transport_meta)
            && (members.is_empty() || members.iter().any(|m| self.friend_at(p, m).is_some()))
    }

    /// The friend who has `address`, where `p` was written, if their word counts.
    fn friend_at(&self, p: &InboundParams, address: &str) -> Option<FriendRecord> {
        let friends = &self.inner.friends;
        let found = friends.lookup_in_tenant(&p.transport, address, tenant_of(p));
        found.filter(may_speak_for)
    }

    /// Whether `by`, who added whoever sent `p` to their group, is a friend who is still in it.
    pub(super) fn brought_by(&self, by: &str, p: &InboundParams) -> bool {
        identity::is_group(&p.transport, &p.transport_meta)
            && self
                .friend_at(p, by)
                .is_some_and(|f| self.is_in(&f.id, p).unwrap_or(true))
    }

    /// Whether the friend `id` is in the group `p` was written in. `None` when its sense didn't say
    /// who is.
    fn is_in(&self, id: &str, p: &InboundParams) -> Option<bool> {
        let members = identity::handles(&p.transport_meta);
        let there = |m: &String| self.friend_at(p, m).is_some_and(|f| f.id == id);
        (!members.is_empty()).then(|| members.iter().any(there))
    }

    /// Whether a friend said that whoever sent `p` is with them, and is in this group too. Where
    /// the sense can't say who is in it, it holds in the group it was said in.
    pub(super) fn spoken_for(&self, p: &InboundParams) -> bool {
        if !identity::is_group(&p.transport, &p.transport_meta) {
            return false;
        }
        let given = match self.vouches() {
            Ok(given) => given,
            Err(error) => {
                self.emit("vouches_not_read", Level::Error, &[("error", json!(error))]);
                return false;
            }
        };
        given.iter().any(|(_, _, v)| {
            v.transport == p.transport
                && same_person(&p.transport, &v.address, &p.sender_external_id)
                && self.is_in(&v.by, p).unwrap_or_else(|| {
                    v.chats.contains(&p.conversation_id)
                        && (self.inner.friends.records().iter())
                            .any(|f| f.id == v.by && may_speak_for(f))
                })
        })
    }

    /// Every word kept, with its record's id and generation.
    fn vouches(&self) -> Result<Vec<(String, u64, Vouch)>, String> {
        let kept = self.inner.store.list(KIND_VOUCHES);
        let mut vouches = Vec::new();
        for record in kept.map_err(|e| e.to_string())? {
            let vouch = serde_json::from_value(record.body).map_err(|e| e.to_string())?;
            vouches.push((record.id, record.generation, vouch));
        }
        Ok(vouches)
    }

    /// Whether `session`'s turn answers something the owner wrote. A side turn may answer somebody
    /// other than who last wrote, so it never does, nor does one that says what another session
    /// brought, which comes in under the name of who asked for it.
    pub fn answers_owner(&self, session: &str) -> bool {
        let brought = (lock(&self.inner.convs).running.values()).any(|c| {
            c.turn.session_id == session && relay::is_relay(&c.turn.opening.params.transport_meta)
        });
        let asked = (!brought && !session.ends_with(ouro_core::waiting::BESIDE))
            .then(|| self.asked_by(session, None, Trust::Family))
            .flatten();
        let friend = asked.and_then(|(_, p)| self.friend_at(&p, &p.sender_external_id));
        friend.is_some_and(|f| self.inner.friends.owner().is_some_and(|o| o.id == f.id))
    }

    /// Keeps the word of whoever `session`'s turn answers that `address` is with them, or with
    /// `take_back` forgets it. Says why not when it can't be theirs to give.
    pub fn vouch(&self, session: &str, address: &str, take_back: bool) -> Result<Vouched, String> {
        let said = self.asked_by(session, None, Trust::Friend);
        let friend = said.and_then(|(_, p)| Some((self.friend_at(&p, &p.sender_external_id)?, p)));
        let Some((friend, p)) = friend else {
            return Err(
                "only somebody you know as a friend, in the chat they write to you in, can say \
                 who is with them. Here, change the person's own friend record instead"
                    .into(),
            );
        };
        let address = match p.transport.as_str() {
            "imessage" => reachable_address(address).ok_or_else(|| {
                format!("`{address}` isn't a whole phone number, like +15550100001, or an email")
            })?,
            _ => address.trim().to_string(),
        };
        let given = self.vouches()?;
        let given = given.into_iter().find(|(_, _, v)| {
            v.by == friend.id
                && v.transport == p.transport
                && same_person(&p.transport, &v.address, &address)
        });
        let store = &self.inner.store;
        if take_back {
            let Some((id, generation, _)) = given else {
                return Err(format!("{} gave no word for {address}", friend.name));
            };
            store
                .delete_record(KIND_VOUCHES, &id, generation)
                .map_err(|e| e.to_string())?;
            return Ok(Vouched {
                address,
                by: friend.name,
                only_here: false,
            });
        }
        let friends = &self.inner.friends;
        let who = friends.lookup_in_tenant(&p.transport, &address, tenant_of(&p));
        if who.as_ref().is_some_and(FriendRecord::revoked) {
            return Err(format!(
                "{address} was shut out, and only family can let them back in"
            ));
        }
        if let Some(known) = who.filter(|f| f.standing() > Trust::Stranger) {
            return Err(format!(
                "{} (friend_id: {}) has that address, and can write to you already",
                known.name, known.id
            ));
        }
        // iMessage lists a group's people; the others don't, so a word given elsewhere can't hold.
        let in_group = identity::is_group(&p.transport, &p.transport_meta);
        let only_here = match in_group {
            true => p.transport != "imessage" && identity::handles(&p.transport_meta).is_empty(),
            false if p.transport != "imessage" => {
                return Err(format!(
                    "nothing here says who is in which group, so {}'s word counts only in the \
                     group it is given in. Ask them to say it there",
                    friend.name
                ));
            }
            false => false,
        };
        let mut chats = given
            .as_ref()
            .map_or_else(BTreeSet::new, |(_, _, v)| v.chats.clone());
        chats.insert(p.conversation_id.clone());
        let vouch = Vouch {
            transport: p.transport.clone(),
            address: address.clone(),
            by: friend.id.clone(),
            chats,
            at_ms: self.now(),
        };
        let body = serde_json::to_value(vouch).map_err(|e| e.to_string())?;
        match given {
            Some((id, generation, _)) => store
                .cas_update(KIND_VOUCHES, &id, generation, &body)
                .map(|_| ()),
            None => {
                let id = digest(&json!([p.transport, friend.id, address]));
                store.put_record(KIND_VOUCHES, &id, &body).map(|_| ())
            }
        }
        .map_err(|e| e.to_string())?;
        Ok(Vouched {
            address,
            by: friend.name,
            only_here,
        })
    }

    /// Tells a stranger, once in their own chat and once in each group, that the agent only talks
    /// with people it knows. Only where somebody types to the agent, and in a group only when they
    /// speak to it. Returns whether they have been told.
    pub(super) fn answer_stranger(&self, job: &Job) -> bool {
        let p = &job.params;
        let typed =
            (lock(&self.inner.links).get(&job.sense_id)).is_some_and(|l| l.capabilities.typing);
        // A short code or a business writes to everybody, and reads no answer.
        let person =
            p.transport != "imessage" || reachable_address(&p.sender_external_id).is_some();
        let in_group = identity::is_group(&p.transport, &p.transport_meta);
        // After an outage, what strangers wrote days ago comes in as new.
        let old = p.sent_at > 0 && self.now().saturating_sub(p.sent_at) >= STALE_OWED_MS;
        if !(typed && person)
            || old
            || (job.said().is_none() && job.files.is_empty())
            || job.is_control()
            || job.is_bare_reaction()
            || (in_group && !self.is_for_me(p))
        {
            return false;
        }
        let (place, line) = match in_group {
            true => (
                p.conversation_id.as_str(),
                "Hi! I don't know you yet, so I can't answer you here. If someone I know in this \
                 chat tells me you're with them, I can.",
            ),
            false => (
                "direct",
                "Hi! I only talk with people I know, so I can't answer you here.",
            ),
        };
        // The journal sends one key once, whatever happens in between.
        let key = digest(&json!([p.transport, place, p.sender_external_id]));
        let key = format!("stranger-told:{key}");
        let sent = self.send_proactive(&job.sense_id, &p.conversation_id, line, &key);
        if let Err(why) = &sent {
            self.emit(
                "stranger_not_told",
                Level::Warn,
                &[("sense_id", json!(job.sense_id)), ("error", json!(why))],
            );
        }
        sent.is_ok()
    }
}
