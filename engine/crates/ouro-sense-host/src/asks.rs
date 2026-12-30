//! A job's question in the chat that made the job: what the job waits to run, as text, and the
//! answer a person sends there. Only code reads an answer; the agent is told what it did.
//!
//! The question and its answer are write-once facts beside the host's other decisions
//! (`decisions.rs`). The scheduler asks, and resumes the job on the answer or on silence.

use super::{Host, InboundApprovalBinding, reply_target, unified_threads};
use crate::identity;
use crate::runner::ApprovalPrompt;
use ouro_arc::SideEffectStatus;
use ouro_core::exec::Trust;
use ouro_core::policy::ApprovalCheckpoint;
use ouro_sense_sdk::{AskedBy, ContentBlock, InboundParams};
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
    pub summary: String,
    /// The whole message, kept so that a retry sends the same words.
    pub text: String,
    /// Whom the job is for, when another agent passed on their ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<AskedBy>,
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

impl Host {
    /// The question `checkpoint` puts to `conversation`: `title` names the job, and `asked_by`
    /// whom another agent asked for it for. Asking again gives the same one.
    pub fn put_question(
        &self,
        checkpoint: &ApprovalCheckpoint,
        title: &str,
        sense: &str,
        conversation: &str,
        asked_by: Option<AskedBy>,
    ) -> Result<Ask, String> {
        if let Some(ask) = self.asked(&checkpoint.id)? {
            return Ok(ask);
        }
        let store = &self.inner.store;
        let count = store.incr_counter("decisions:asked", 1);
        let number = count.map_err(|e| e.to_string())? + NUMBERED_AFTER;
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
        let text = format!(
            "\"{title}\" is waiting for a yes. Request {number}: {}\n\n{}\n\nSend \"approve \
             {number}\" or \"deny {number}\" within {minutes} min. Without an answer it won't run.",
            prompt.summary,
            self.asked_arguments(&prompt),
        );
        let ask = Ask {
            number,
            sense: sense.into(),
            conversation: conversation.into(),
            checkpoint_id: prompt.checkpoint_id,
            digest: prompt.digest,
            min_trust: prompt.min_trust,
            session: checkpoint.session_id.clone(),
            asker_trust: checkpoint.asker_trust,
            summary: prompt.summary,
            text,
            asked_by,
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
        self.ask_fact(&ask_key(checkpoint_id))
    }

    /// What a person answered the question for `checkpoint_id`.
    pub fn ask_answer(&self, checkpoint_id: &str) -> Result<Option<AskAnswer>, String> {
        self.ask_fact(&answer_key(checkpoint_id))
    }

    fn ask_fact<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>, String> {
        let found = self.inner.store.side_effect_payload(key);
        let found = found.map_err(|e| e.to_string())?;
        found
            .map(|body| serde_json::from_value(body).map_err(|e| e.to_string()))
            .transpose()
    }

    /// The questions open in `p`'s chat for whoever sent `p`, each with the id of the message that
    /// asked it, or `None` when nothing confirmed that message.
    fn open_asks(
        &self,
        sense: &str,
        p: &InboundParams,
    ) -> Result<Vec<(Ask, Option<String>)>, String> {
        let store = &self.inner.store;
        // Someone another agent asks for sees the questions of their own jobs, and Family all. What
        // the agent says of them counts only as far as the agent itself is trusted.
        let only = identity::asked_by(p)
            .filter(|_| self.trust_here(sense, p) < Trust::Family)
            .map(|asked| identity::asker_key(&asked));
        let waiting = store.list_approvals(Some(self.now()));
        let mut open = Vec::new();
        for cp in waiting.map_err(|e| e.to_string())? {
            let Some(ask) = self.asked(&cp.id)? else {
                continue;
            };
            let here = ask.conversation == p.conversation_id
                && (ask.sense == sense || ask.sense == p.transport);
            let theirs = only.is_none() || ask.asked_by.as_ref().map(identity::asker_key) == only;
            if !here || !theirs || !cp.stage.is_pending() || self.ask_answer(&cp.id)?.is_some() {
                continue;
            }
            let sent = store.get_side_effect_and_payload(&ask_send_key(&cp.id));
            let sent = sent.map_err(|e| e.to_string())?.0;
            let Some(sent) = sent.filter(|r| r.status != SideEffectStatus::Cleared) else {
                continue;
            };
            let id = |r: serde_json::Value| r["external_message_id"].as_str().map(String::from);
            open.push((ask, sent.receipt.and_then(id)));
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
            .map(|(ask, _)| format!("{} ({})", ask.number, ask.summary))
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
                       here. It was answered already, ran out of time, or its job was cancelled.]"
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
                 needs the number, such as \"approve {}\"{}. If they meant one of these, ask \
                 which.]",
                waiting.join("; "),
                open[0].0.number,
                match exact {
                    true => ", or a reply to that very message",
                    false => "",
                },
            ),
        })
    }

    /// How far an answer from whoever sent `p` counts. A sense's word for a stranger lets them
    /// talk, never approve.
    fn trust_here(&self, sense: &str, p: &InboundParams) -> Trust {
        (self.inner.config.binding(sense))
            .and_then(|b| identity::bind_inbound(b, self.inner.friends.as_ref(), p, || false).ok())
            .map_or(Trust::Stranger, |sender| sender.effective)
    }

    fn answer_to(&self, sense: &str, p: &InboundParams, ask: &Ask, approved: bool) -> AskReading {
        let (number, summary) = (ask.number, &ask.summary);
        let trust = self.trust_here(sense, p);
        if trust < ask.min_trust {
            return AskReading {
                answers: None,
                note: format!(
                    "[This didn't answer request {number} ({summary}), which still waits: only \
                     someone with {:?} trust or higher can.]",
                    ask.min_trust
                ),
            };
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

    /// Keeps the answer `reading` holds, for the scheduler to act on. The first one counts.
    pub(super) fn keep_answer(&self, key: &str, reading: &mut AskReading) {
        let Some((checkpoint_id, answer)) = &reading.answers else {
            return;
        };
        let body = serde_json::to_value(answer).map_err(|e| e.to_string());
        let kept = body
            .and_then(|body| {
                (self.inner.store)
                    .save_side_effect_payload(&answer_key(checkpoint_id), &body)
                    .map_err(|e| e.to_string())
            })
            .and_then(|()| self.ask_answer(checkpoint_id));
        match kept {
            Ok(Some(first)) if first.approved == answer.approved => {}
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
