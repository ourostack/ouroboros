//! A job's question in the chat that made the job: what the job waits to run, as text, and the
//! answer a person sends there. Only code reads an answer; the agent is told what it did.
//!
//! The question and its answer are write-once facts beside the host's other decisions
//! (`decisions.rs`). The scheduler asks, and resumes the job on the answer or on silence.

use super::{Host, InboundApprovalBinding, reply_target, unified_threads, whole_arguments};
use crate::identity;
use crate::runner::ApprovalPrompt;
use ouro_arc::{ArcStore, SideEffectStatus};
use ouro_core::exec::Trust;
use ouro_core::policy::{ApprovalCheckpoint, answer_needs};
use ouro_sense_sdk::{ContentBlock, InboundParams};
use serde::{Deserialize, Serialize};

/// Questions are numbered from 101, so `1` and `2` stay a chat card's own Approve and Deny.
/// Chosen with this feature on 2026-12-29, to keep the two apart; nothing depends on the size.
const NUMBERED_AFTER: u64 = 100;

fn ask_key(checkpoint_id: &str) -> String {
    format!("decisions:ask:{checkpoint_id}")
}

fn answer_key(checkpoint_id: &str) -> String {
    format!("decisions:ask_answer:{checkpoint_id}")
}

/// The side-effect key a question is sent under.
pub fn ask_send_key(checkpoint_id: &str) -> String {
    format!("ask:{checkpoint_id}")
}

/// The session whose turn stopped at `checkpoint_id`, once its question has been made.
pub fn asked_by(store: &ArcStore, checkpoint_id: &str) -> ouro_arc::Result<Option<String>> {
    let ask = store.side_effect_payload(&ask_key(checkpoint_id))?;
    Ok(ask.and_then(|a| Some(a["session"].as_str()?.to_string())))
}

/// Whether the message sent under `key` is out: its sense took it, or may have without saying so.
/// One still on its way isn't, nor one that is known not to have arrived whole.
pub fn is_out(store: &ArcStore, key: &str) -> Result<bool, String> {
    let sent = store.get_side_effect(key).map_err(|e| e.to_string())?;
    match sent.map(|r| r.status) {
        Some(SideEffectStatus::Receipt) => Ok(true),
        Some(SideEffectStatus::Unknown) => {
            let part = store.arrived_in_part(key).map_err(|e| e.to_string())?;
            Ok(!part)
        }
        _ => Ok(false),
    }
}

/// A job's question, as its chat was asked it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub number: u64,
    pub sense: String,
    pub conversation: String,
    pub checkpoint_id: String,
    pub digest: String,
    pub min_trust: Trust,
    /// The job's session, and whose trust it runs with.
    pub session: String,
    pub asker_trust: Trust,
    /// The turn that asked, kept after its checkpoint is retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_key: Option<String>,
    pub summary: String,
    /// The whole message, kept so that a retry sends the same words. Empty when the call's
    /// arguments can't be read: nobody is asked for a yes to what they can't be shown.
    pub text: String,
    /// What the job would run, when it is too long for `text`: the messages that go out first.
    #[serde(default)]
    pub before: Vec<String>,
}

impl Ask {
    /// The messages that ask it, in order, each with the key it is sent under. The last one holds
    /// the number.
    pub fn messages(&self) -> impl Iterator<Item = (String, &str)> {
        let last = ask_send_key(&self.checkpoint_id);
        let key = last.clone();
        let before = (self.before.iter().enumerate())
            .map(move |(nth, text)| (format!("{key}:{nth}"), &**text));
        before.chain([(last, &*self.text)])
    }

    /// Whether all of it is out, as [`is_out`] has it.
    pub fn is_out(&self, store: &ArcStore) -> Result<bool, String> {
        for (key, _) in self.messages() {
            if !is_out(store, &key)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// What a person answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskAnswer {
    pub approved: bool,
    pub trust: Trust,
}

/// What a message did about its chat's questions, kept with the message in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AskReading {
    /// The question it answers, when it answers one.
    pub answers: Option<(String, AskAnswer)>,
    /// The line the agent reads above the person's words.
    pub note: String,
}

/// A short message that could be an answer.
#[derive(Debug, PartialEq, Eq)]
struct Words {
    /// Yes or no, when it says either.
    says: Option<bool>,
    /// Whether it says so with `approve` or `deny`, which people don't use in passing.
    outright: bool,
    number: Option<u64>,
}

fn words_of(text: &str) -> Option<Words> {
    let text = text.to_lowercase();
    let mut parts = text
        .split_whitespace()
        .map(|part| part.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|part| !part.is_empty());
    let (first, second) = (parts.next()?, parts.next());
    if parts.next().is_some() {
        return None;
    }
    let number = |part: &str| part.parse::<u64>().ok();
    let (says, outright) = match first {
        "approve" => (true, true),
        "deny" => (false, true),
        "yes" => (true, false),
        "no" => (false, false),
        _ => {
            return (second.is_none())
                .then(|| number(first))
                .flatten()
                .map(|n| Words {
                    says: None,
                    outright: false,
                    number: Some(n),
                });
        }
    };
    let number = match second {
        Some(part) => Some(number(part)?),
        None => None,
    };
    Some(Words {
        says: Some(says),
        outright,
        number,
    })
}

/// The question for `checkpoint_id` kept in `store`, if one was put.
pub fn asked_in(store: &ArcStore, checkpoint_id: &str) -> Result<Option<Ask>, String> {
    fact_in(store, &ask_key(checkpoint_id))
}

/// What a person answered to the question for `checkpoint_id` kept in `store`.
pub fn answer_in(store: &ArcStore, checkpoint_id: &str) -> Result<Option<AskAnswer>, String> {
    fact_in(store, &answer_key(checkpoint_id))
}

fn fact_in<T: serde::de::DeserializeOwned>(
    store: &ArcStore,
    key: &str,
) -> Result<Option<T>, String> {
    let found = store.side_effect_payload(key);
    let found = found.map_err(|e| e.to_string())?;
    found
        .map(|body| serde_json::from_value(body).map_err(|e| e.to_string()))
        .transpose()
}

impl Host {
    /// The question `checkpoint` puts to `conversation`: `title` names the job. Asking again
    /// gives the same one.
    pub fn put_question(
        &self,
        checkpoint: &ApprovalCheckpoint,
        title: &str,
        sense: &str,
        conversation: &str,
    ) -> Result<Ask, String> {
        if let Some(ask) = self.asked(&checkpoint.id)? {
            return Ok(ask);
        }
        let prompt = ApprovalPrompt {
            checkpoint_id: checkpoint.id.clone(),
            digest: checkpoint.digest.clone(),
            summary: format!("Run `{}`", checkpoint.tool_call.name),
            min_trust: checkpoint.min_approver_trust,
            expires_at_ms: checkpoint.expires_at_ms,
        };
        let minutes = checkpoint
            .expires_at_ms
            .saturating_sub(self.now())
            .div_ceil(60_000);
        let store = &self.inner.store;
        let count = store.incr_counter("decisions:asked", 1);
        let number = count.map_err(|e| e.to_string())? + NUMBERED_AFTER;
        let (before, text) = match self.stored_arguments(&prompt) {
            Some(arguments) => {
                let (before, arguments) = whole_arguments(&arguments);
                let text = format!(
                    "\"{title}\" is waiting for a yes. Request {number}: {}\n\n{arguments}\n\n\
                     Send \"approve {number}\" or \"deny {number}\" within {minutes} min. Without \
                     an answer it won't run.",
                    prompt.summary,
                );
                (before, text)
            }
            None => Default::default(),
        };
        let ask = Ask {
            number,
            sense: sense.into(),
            conversation: conversation.into(),
            checkpoint_id: prompt.checkpoint_id,
            digest: prompt.digest,
            min_trust: prompt.min_trust,
            session: checkpoint.session_id.clone(),
            asker_trust: checkpoint.asker_trust,
            turn_key: checkpoint.answers.clone().map(|answers| {
                ouro_core::exec::Answering::going_on(answers)
                    .key()
                    .to_string()
            }),
            summary: prompt.summary,
            text,
            before,
        };
        let body = serde_json::to_value(&ask).map_err(|e| e.to_string())?;
        store
            .save_side_effect_payload(&ask_key(&ask.checkpoint_id), &body)
            .map_err(|e| e.to_string())?;
        // Another process may have asked first; its words are the ones that count.
        Ok(self.asked(&ask.checkpoint_id)?.unwrap_or(ask))
    }

    /// The question already made for `checkpoint_id`, sent or not.
    pub fn asked(&self, checkpoint_id: &str) -> Result<Option<Ask>, String> {
        asked_in(&self.inner.store, checkpoint_id)
    }

    /// What a person answered the question for `checkpoint_id`.
    pub fn ask_answer(&self, checkpoint_id: &str) -> Result<Option<AskAnswer>, String> {
        answer_in(&self.inner.store, checkpoint_id)
    }

    /// The questions open in `p`'s chat that went out whole, each with the id of the message that
    /// asked it, or `None` when nothing confirmed that message.
    fn open_asks(
        &self,
        sense: &str,
        p: &InboundParams,
    ) -> Result<Vec<(Ask, Option<String>)>, String> {
        let store = &self.inner.store;
        let waiting = store.list_approvals(Some(self.now()));
        let mut open = Vec::new();
        for cp in waiting.map_err(|e| e.to_string())? {
            let Some(ask) = self.asked(&cp.id)? else {
                continue;
            };
            let here = ask.conversation == p.conversation_id
                && (ask.sense == sense || ask.sense == p.transport);
            if !here || !cp.stage.is_pending() || self.ask_answer(&cp.id)?.is_some() {
                continue;
            }
            if !ask.is_out(store)? {
                continue;
            }
            let sent = store.get_side_effect(&ask_send_key(&cp.id));
            let receipt = sent.map_err(|e| e.to_string())?.and_then(|r| r.receipt);
            let id = |r: serde_json::Value| r["external_message_id"].as_str().map(String::from);
            open.push((ask, receipt.and_then(id)));
        }
        open.sort_by_key(|(ask, _)| ask.number);
        Ok(open)
    }

    /// What `p` does about the questions open in its chat. `None` for a message that has nothing
    /// to do with one, and for an answer to the chat's own `card`.
    pub(super) fn read_ask(
        &self,
        sense: &str,
        p: &InboundParams,
        card: Option<&InboundApprovalBinding>,
    ) -> Option<AskReading> {
        let [ContentBlock::Text { text }] = p.content_blocks.as_slice() else {
            return None;
        };
        if !p.attachments.is_empty() {
            return None;
        }
        let words = words_of(text)?;
        let open = match self.open_asks(sense, p) {
            Ok(open) => open,
            Err(e) => {
                self.alert("asks_unread", &p.idempotency_key, &e);
                return None;
            }
        };
        // iMessage names only the message that opened the thread, so a yes there may answer
        // anything said in it since.
        let exact = !unified_threads(&p.transport);
        let target = reply_target(p);
        let replies = target.is_some();
        let replied = (target.filter(|_| exact)).and_then(|id| {
            open.iter()
                .find(|(_, sent)| sent.as_deref() == Some(id.as_str()))
        });
        let chosen = match (words.number, words.says) {
            (Some(n), _) => open.iter().find(|(ask, _)| ask.number == n),
            (None, Some(_)) if replied.is_some() => replied,
            // One they may never have seen needs its number.
            (None, Some(_)) if words.outright && !replies && card.is_none() && open.len() == 1 => {
                open.first().filter(|(_, sent)| sent.is_some())
            }
            _ => None,
        };
        if let Some((ask, _)) = chosen {
            return Some(self.answer_to(sense, p, ask, words.says.unwrap_or(true)));
        }
        let mut waiting: Vec<_> = open
            .iter()
            .map(|(ask, sent)| match sent {
                Some(_) => format!("{} ({})", ask.number, ask.summary),
                // Only the request itself may show them its number.
                None => format!("one that may not have arrived ({})", ask.summary),
            })
            .collect();
        match words.number {
            // `1` and `2` are the card's own.
            Some(n) if n <= NUMBERED_AFTER && (card.is_some() || open.is_empty()) => return None,
            // A number on its own may answer anything the two were talking about.
            Some(_) if words.says.is_none() && open.is_empty() => return None,
            Some(_) => {}
            None if open.is_empty() => return None,
            None if card.is_some() && !words.outright => return None,
            None => {}
        }
        if waiting.is_empty() {
            return Some(AskReading {
                answers: None,
                note: "[This approved and denied nothing: no request with that number is open \
                       here. It was answered already, ran out of time, its job was cancelled, what \
                       it was for was settled or put on hold elsewhere, or not all of it had \
                       arrived yet: once they can see all of it, they can send this again.]"
                    .into(),
            });
        }
        if card.is_some() {
            waiting.push("the card in this chat (reply 1 or 2)".into());
        }
        Some(AskReading {
            answers: None,
            note: format!(
                "[This approved and denied nothing. Waiting for an answer here: {}. An answer \
                 needs the number in the request, such as \"approve {}\"{}. If they meant one of \
                 these, ask which.]",
                waiting.join("; "),
                (open.iter().find(|(_, sent)| sent.is_some()))
                    .map_or("<number>".into(), |(ask, _)| ask.number.to_string()),
                match exact {
                    true => ", or a reply to that very message",
                    false => "",
                },
            ),
        })
    }

    fn answer_to(&self, sense: &str, p: &InboundParams, ask: &Ask, approved: bool) -> AskReading {
        let (number, summary) = (ask.number, &ask.summary);
        // A sense's word for a stranger lets them talk, never approve.
        let sender = (self.inner.config.binding(sense))
            .and_then(|b| identity::bind_inbound(b, &self.inner.friends, p, || false).ok());
        let trust = (sender.as_ref()).map_or(Trust::Stranger, |sender| sender.effective);
        let needed = answer_needs(approved, ask.min_trust, ask.asker_trust);
        if trust < needed {
            return AskReading {
                answers: None,
                note: format!(
                    "[This didn't answer request {number} ({summary}), which still waits: only \
                     someone with {} can.]",
                    needed.at_least()
                ),
            };
        }
        // Someone else trusted may read a group too.
        if identity::is_group(&p.transport, &p.transport_meta) {
            let source = self.inner.store.source_for_session(&ask.session, None);
            let asker = source.ok().and_then(|source| source.said_by);
            if asker.is_none() || asker != sender.and_then(|sender| sender.friend_id) {
                let who = match asker {
                    Some(_) => "only the person who asked for the job can answer it here",
                    None => {
                        "nothing says who here asked for the job, so it is answered with \
                             `ouro-v2 approvals` on the agent's computer"
                    }
                };
                return AskReading {
                    answers: None,
                    note: format!(
                        "[This didn't answer request {number} ({summary}), which still waits: \
                         {who}.]"
                    ),
                };
            }
        }
        let did = match approved {
            true => "approved",
            false => "denied",
        };
        AskReading {
            answers: Some((ask.checkpoint_id.clone(), AskAnswer { approved, trust })),
            note: format!(
                "[This {did} request {number} ({summary}). The job that asked has the answer and \
                 goes on in its own session, so don't do it here.]"
            ),
        }
    }

    /// Keeps the answer `reading` holds, for the scheduler to act on. The first one counts. A
    /// message that just came in is at `seq` in the journal.
    pub(super) fn keep_answer(&self, key: &str, seq: Option<u64>, reading: &mut AskReading) {
        let Some((checkpoint_id, answer)) = &reading.answers else {
            return;
        };
        let body = serde_json::to_value(answer).map_err(|e| e.to_string());
        let kept = body
            .and_then(|body| {
                (self.inner.store)
                    .save_side_effect_payload_with_approval(&answer_key(checkpoint_id), &body, None)
                    .map_err(|e| e.to_string())
            })
            .and_then(|counts| Ok((counts, self.ask_answer(checkpoint_id)?)));
        match kept {
            Ok((counts, Some(first))) if first.approved == answer.approved => {
                // A second yes may be newer than a wait that came after the first.
                if let Some(seq) = seq.filter(|_| counts && answer.approved) {
                    self.inner.runner.hears_yes(checkpoint_id, seq);
                }
            }
            Ok(_) => {
                reading.note = "[Another answer to that request came first and counts.]".into()
            }
            Err(e) => {
                self.alert("ask_answer_not_kept", key, &e);
                reading.note =
                    "[This answer couldn't be saved, so it approved and denied nothing. \
                                Ask them to send it again.]"
                        .into();
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::HostConfig;
    use crate::friends::StaticFriends;
    use crate::host::HostParts;
    use crate::media::MediaPolicy;
    use crate::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
    use ouro_core::exec::CancelToken;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Heard(Mutex<Vec<u64>>);

    impl TurnRunner for Heard {
        fn hears_yes(&self, _: &str, seq: u64) {
            self.0.lock().unwrap().push(seq);
        }

        fn run(&self, _: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
            unreachable!()
        }

        fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
            unreachable!()
        }
    }

    #[test]
    fn only_the_yes_that_counts_lets_a_job_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let heard = Arc::new(Heard::default());
        let host = Host::new(HostParts {
            config: HostConfig::new("testagent", MediaPolicy::new(&dir.path().join("staging"))),
            store: ArcStore::open_bundle(dir.path()).unwrap(),
            friends: Arc::new(StaticFriends(Vec::new())),
            runner: heard.clone(),
            clock: Arc::new(ouro_core::exec::SystemClock),
            telemetry: Arc::new(ouro_core::telemetry::MemorySink::default()),
        });
        let mut yes = AskReading {
            answers: Some((
                "checkpoint".into(),
                AskAnswer {
                    approved: true,
                    trust: Trust::Family,
                },
            )),
            note: String::new(),
        };
        // Both were read as answers while the question was open.
        host.keep_answer("first", Some(3), &mut yes);
        host.keep_answer("second", Some(5), &mut yes);
        assert_eq!(*heard.0.lock().unwrap(), [3]);
    }

    #[test]
    fn only_a_short_plain_answer_reads_as_one() {
        let words = |says, outright, number| {
            Some(Words {
                says,
                outright,
                number,
            })
        };
        assert_eq!(words_of("Approve 101."), words(Some(true), true, Some(101)));
        assert_eq!(words_of("deny #102"), words(Some(false), true, Some(102)));
        assert_eq!(words_of("Yes!"), words(Some(true), false, None));
        assert_eq!(words_of(" 101 "), words(None, false, Some(101)));
        for talk in [
            "yes please",
            "approve it",
            "101 people",
            "no 101 is fine",
            "",
            "ok",
        ] {
            assert_eq!(words_of(talk), None, "{talk}");
        }
    }
}
