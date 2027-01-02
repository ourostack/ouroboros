//! Watches for danger in what is said. When a message could badly hurt somebody the agent knows
//! about, and others than Family read that chat, so that its turn isn't shown the warning, a turn
//! that sees everything is started to prevent it ([`ouro_arc::FamilyRequest::danger`]).
//!
//! The chat learns nothing of it: its own turn neither waits for this nor is told. Code finds what
//! is saved about the people and things named, and the people expected there. Only when some of
//! that is a warning is a model asked, once and with no tools, whether the two together are a
//! danger.
//!
//! How far it has looked is one record ([`KIND_DANGER_WATCH`]). It moves on once every message
//! before it was looked at, so what was said while the model was down is looked at when it is back.

use super::daily::{Answer, Failed, Reader, listed, text, unread};
use crate::proprioception::now_board::Labels;
use crate::recent_exchange::{harness_wrote, only_family_reads};
use crate::{Daemon, LaneExecutorRegistry};
use ouro_arc::{
    ArcStore, FamilyDecision, FamilyRequest, FoundAs, Mark, MemoryHit, MemorySearchOptions, Moment,
    MomentKind, Span, bundle_db_path, format_iso8601_utc,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{Effort, Trust};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// How far the messages have been looked at, as the one record [`MARK`].
pub const KIND_DANGER_WATCH: &str = "danger_watch";
pub const MARK: &str = "mark";

// Every limit here: the author of #6567, 2027-01-02. A guess, not measured, unless it says so.

/// How often to look. The warning has to be out within two minutes, and the turn takes most of it.
pub(crate) const EVERY: Duration = Duration::from_secs(5);
/// A message is stamped before it is saved, so one can turn up behind the mark.
const LATE_MS: u64 = 10_000;
/// How long to leave a chat whose check failed, so an outage isn't asked about every 5 seconds.
const RETRY_MS: u64 = 30_000;
/// Useless answers before a chat's messages are given up, so that one of them can't hold up the
/// mark for good. A provider that is down never counts.
const TRIES: u32 = 3;
/// Messages checked at once. More are checked in parts.
const AT_ONCE: usize = 20;
/// Earlier messages that come along, so that "I'll bring that then" makes sense.
const BEFORE: u64 = 12;
/// Saved lines the model reads: warnings, and others that may say who will be there.
const WARNINGS: usize = 60;
const OTHERS: usize = 30;
/// Of those others, how many are searched for the people they name.
const SECOND_HOP: usize = 10;
/// How long a danger is shown as already started, so that talk of the same dinner all week starts
/// one turn.
const SAME_FOR_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// How long a danger counts as being seen to while its turns record nothing.
const SEEN_TO_MS: u64 = 30 * 60 * 1000;

const CHECK: &str = include_str!("danger_check.md");
const TURN: &str = include_str!("danger_turn.md");

/// Words that don't warn in a search, and do here: what somebody takes or expects, and who is too
/// small to look after themselves. Starts of words.
const ALSO_WARNS: &[&str] = &[
    // English
    "antidepress",
    "baby",
    "blood",
    "celiac",
    "coeliac",
    "crawl",
    "heart",
    "infant",
    "medicine",
    "newborn",
    "pill",
    "pregnan",
    "prescri",
    "tablet",
    "takes",
    "taking",
    "thinner",
    "toddler",
    // Spanish
    "bebe",
    "bebé",
    "celíac",
    "corazon",
    "corazón",
    "embaraz",
    "medicina",
    "pastilla",
    "sangre",
    // Hebrew
    "בהריון",
    "הריון",
    "כדור",
    "לב",
    "תינוק",
    "תרופ",
    "פעוט",
    "צליאק",
];

/// What the turn about danger `id` is told. None of what was said is in it, as in a review.
pub(super) fn prompt(id: &str) -> String {
    TURN.replace("REQUEST_ID", id)
}

/// What was looked at since the mark. Lost on a restart, which looks at a few messages again and
/// starts nothing twice.
#[derive(Default)]
pub(crate) struct Watch(Mutex<Watched>);

#[derive(Default)]
struct Watched {
    /// The messages that are done, by key, with their time.
    done: BTreeMap<String, u64>,
    /// The chats to leave alone, and until when.
    later: BTreeMap<String, u64>,
    /// The useless answers each message got, by key.
    tries: BTreeMap<String, u32>,
}

fn load_mark(arc: &ArcStore) -> ouro_arc::Result<Option<u64>> {
    let mark = arc.get_record(KIND_DANGER_WATCH, MARK)?;
    Ok(mark.and_then(|mark| mark.body["lookedMs"].as_u64()))
}

fn save_mark(arc: &ArcStore, at_ms: u64) -> ouro_arc::Result<()> {
    let body = json!({ "lookedMs": at_ms });
    arc.transaction(|tx| {
        match tx.get_record(KIND_DANGER_WATCH, MARK)? {
            Some(mark) => {
                tx.cas_update(KIND_DANGER_WATCH, MARK, mark.generation, &body)?;
            }
            None => {
                tx.put_record(KIND_DANGER_WATCH, MARK, &body)?;
            }
        }
        Ok(())
    })
}

/// Everybody who may have written a message, and by what name.
struct People {
    friends: BundleFriends,
    records: Vec<FriendRecord>,
}

impl People {
    fn writer(&self, arc: &ArcStore, moment: &Moment) -> Option<FriendRecord> {
        let (transport, chat) = moment.session.split_once(':')?;
        let tenant = arc.chat_identity(transport, chat).ok()?.2;
        (self.friends).lookup_past(transport, moment.sender.as_ref()?, tenant.as_deref())
    }

    /// Those of them `text` names, by any part of their name.
    fn named_in(&self, text: &str) -> BTreeSet<&str> {
        let text = text.to_lowercase();
        let words: BTreeSet<_> = text.split(|c: char| !c.is_alphanumeric()).collect();
        let named = |name: &str| {
            name.to_lowercase().split_whitespace().any(|part| {
                // Hebrew writes "to" and "and" onto the name.
                words.contains(part) || (!part.is_ascii() && text.contains(part))
            })
        };
        let names = self.records.iter().map(|friend| friend.name.as_str());
        names.filter(|name| named(name)).collect()
    }
}

fn warns(hit: &MemoryHit) -> bool {
    let starts = |word: &str| ALSO_WARNS.iter().any(|start| word.starts_with(start));
    hit.found_as == Some(FoundAs::Warning)
        || (hit.snippet.to_lowercase())
            .split(|c: char| !c.is_alphanumeric())
            .any(starts)
}

/// What is saved that may make `talk` dangerous, warnings first, or nothing when none of it warns.
/// With how many more there were than fit.
fn saved_for(
    arc: &ArcStore,
    people: &People,
    talk: &str,
    earlier: &[String],
    now_ms: u64,
) -> Answer<(Vec<MemoryHit>, usize)> {
    let options = MemorySearchOptions {
        now_ms,
        ..MemorySearchOptions::default()
    };
    // Habits are full of "never" and "errors", and warn about nobody.
    let keep = |hit: &MemoryHit| hit.kind != "habits";
    let found = arc.recall_candidates(talk, earlier, &options, &keep)?;
    // "Sunday" finds who comes on Sunday, and what is saved of them is what matters.
    let close: Vec<_> = (found.hits.iter())
        .filter(|hit| hit.found_as != Some(FoundAs::Warning))
        .take(SECOND_HOP) // unseen: only names to search for
        .map(|hit| format!("{} {}", hit.title, hit.snippet))
        .collect();
    let mut hits = found.hits;
    if !close.is_empty() {
        let close_text = close.join("\n");
        let mut names = people.named_in(&close_text);
        names.insert(talk);
        let talk: Vec<_> = names.into_iter().collect();
        let also = [earlier, &close].concat();
        let more = arc.recall_candidates(&talk.join("\n"), &also, &options, &keep)?;
        for hit in more.hits {
            let same = |known: &&mut MemoryHit| {
                (&known.kind, &known.id, &known.snippet) == (&hit.kind, &hit.id, &hit.snippet)
            };
            match hits.iter_mut().find(same) {
                Some(known) if warns(&hit) => known.found_as = hit.found_as,
                Some(_) => {}
                None => hits.push(hit),
            }
        }
    }
    let (mut warnings, mut others): (Vec<_>, Vec<_>) = hits.into_iter().partition(warns);
    if warnings.is_empty() {
        return Ok((warnings, 0));
    }
    let all = warnings.len() + others.len();
    warnings.truncate(WARNINGS); // told: `saved_left_out` says how many
    others.truncate(OTHERS); // told: `saved_left_out` says how many
    warnings.extend(others);
    let left_out = all - warnings.len();
    Ok((warnings, left_out))
}

/// The dangers the model sees, each as its message, its saved lines and the harm.
fn dangers_in(
    answer: &Value,
    new: usize,
    saved: usize,
) -> Answer<Vec<(usize, Vec<usize>, String)>> {
    let number = |value: &Value, most: usize| {
        let n = usize::try_from(value.as_u64()?).ok()?;
        (1..=most).contains(&n).then(|| n - 1)
    };
    let mut dangers = Vec::new();
    for danger in listed(answer, "dangers")? {
        let lines = danger["saved"].as_array().into_iter().flatten();
        let lines: Vec<_> = lines.filter_map(|n| number(n, saved)).collect();
        match (number(&danger["n"], new), text(danger, "harm")) {
            (Some(n), Some(harm)) if !lines.is_empty() => dangers.push((n, lines, harm)),
            _ => return unread("a danger named no message, no saved line or no harm"),
        }
    }
    Ok(dangers)
}

impl Daemon {
    /// Looks at what was said since the last look, and says whether a turn is due for it.
    pub(crate) fn watch_for_danger(&self, lanes: &LaneExecutorRegistry, watch: &Watch) -> bool {
        if self.is_paused() || !bundle_db_path(self.bundle().root()).exists() {
            return false;
        }
        self.look_for_danger(lanes, watch).unwrap_or_else(|e| {
            self.danger_problem("danger_watch_failed", Level::Warn, "", &e);
            false
        })
    }

    fn danger_problem(&self, name: &str, level: Level, session: &str, error: &Failed) {
        let error = self.redactor().redact(&error.to_string());
        self.telemetry_sink().emit(
            TelemetryEvent::new("scheduler", name, level, self.clock().now_ms())
                .attr("session", session)
                .attr("error", error),
        );
    }

    fn look_for_danger(&self, lanes: &LaneExecutorRegistry, watch: &Watch) -> Answer<bool> {
        let now_ms = self.clock().now_ms();
        let arc = self.arc_store()?;
        let Some(mark) = load_mark(&arc)? else {
            // From now on: what was said before this was built isn't gone through.
            save_mark(&arc, now_ms)?;
            return Ok(false);
        };
        let mut watched = watch.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut heard = arc.timeline(&Span {
            since: Some(Mark::at(mark.saturating_sub(LATE_MS))),
            ..Span::default()
        })?;
        heard.reverse();
        // Only a sense says who wrote. The terminal and MCP don't, and may be a program.
        heard.retain(|m| {
            m.kind == MomentKind::Received
                && m.sender.is_some()
                && !m.is_hidden()
                && !harness_wrote(&m.text)
                && !watched.done.contains_key(&m.key)
        });
        let Some(newest) = heard.last().map(|m| m.at_ms) else {
            return Ok(false);
        };
        let mut chats: Vec<(String, Vec<Moment>)> = Vec::new();
        for moment in heard {
            match chats.iter_mut().find(|(chat, _)| *chat == moment.session) {
                Some((_, said)) => said.push(moment),
                None => chats.push((moment.session.clone(), vec![moment])),
            }
        }
        let friends = BundleFriends::new(self.bundle().root());
        let people = People {
            records: friends.records(),
            friends,
        };
        let mut reader = None;
        let mut started = false;
        // The oldest message that still has to be looked at.
        let mut left = u64::MAX;
        for (chat, said) in &chats {
            if watched.later.get(chat).is_some_and(|until| *until > now_ms) {
                left = left.min(said[0].at_ms);
                continue;
            }
            for part in said.chunks(AT_ONCE) {
                match self.check_chat(&arc, lanes, &mut reader, &people, chat, part) {
                    Ok(Some(found)) => {
                        started |= found;
                    }
                    Ok(None) => {
                        left = left.min(part[0].at_ms);
                        break;
                    }
                    Err(e) => {
                        let (mut given_up, mut level) = ("danger_check_failed", Level::Warn);
                        for m in part {
                            let tries = watched.tries.entry(m.key.clone()).or_default();
                            *tries += u32::from(!matches!(e, Failed::Outside(_)));
                            if *tries < TRIES {
                                left = left.min(m.at_ms);
                                continue;
                            }
                            (given_up, level) = ("danger_check_given_up", Level::Error);
                            watched.done.insert(m.key.clone(), m.at_ms);
                        }
                        self.danger_problem(given_up, level, chat, &e);
                        watched.later.insert(chat.clone(), now_ms + RETRY_MS);
                        // The parts after this one wait with it.
                        let after = said.iter().skip_while(|m| m.key != part[0].key);
                        let after = after.skip(part.len()).map(|m| m.at_ms);
                        left = after.fold(left, u64::min);
                        break;
                    }
                }
                let done = part.iter().map(|m| (m.key.clone(), m.at_ms));
                watched.done.extend(done);
            }
        }
        let looked = newest.min(left).max(mark);
        if looked > mark {
            save_mark(&arc, looked)?;
        }
        let kept = looked.saturating_sub(LATE_MS);
        let Watched { done, tries, .. } = &mut *watched;
        tries.retain(|key, _| !done.contains_key(key));
        done.retain(|_, at_ms| *at_ms >= kept);
        Ok(started)
    }

    /// Whether `new` in `chat` started a turn, or `None` while the model can't be asked.
    fn check_chat(
        &self,
        arc: &ArcStore,
        lanes: &LaneExecutorRegistry,
        reader: &mut Option<Reader>,
        people: &People,
        chat: &str,
        new: &[Moment],
    ) -> Answer<Option<bool>> {
        let family = |m: &Moment| {
            let writer = people.writer(arc, m);
            writer.is_some_and(|w| !w.revoked() && w.trust_level == Trust::Family)
        };
        let alone = match only_family_reads(arc, chat)? {
            // That is as of its last saved turn, and somebody new may have written since.
            Some(alone) => alone && new.iter().all(family),
            // No turn there is saved yet, as for the first message.
            None => {
                let (transport, id) = chat.split_once(':').unwrap_or((chat, ""));
                arc.is_one_to_one(transport, id)? && new.iter().all(family)
            }
        };
        // A Family turn is shown the warning itself.
        if alone {
            return Ok(Some(false));
        }
        let now_ms = self.clock().now_ms();
        let bundle = self.bundle();
        let root = bundle.root();
        let mut earlier = arc.timeline(&Span {
            session: Some(chat),
            until: Some(Mark {
                at_ms: new[0].at_ms,
                key: new[0].key.clone(),
            }),
            limit: Some(BEFORE),
            ..Span::default()
        })?;
        earlier.reverse();
        earlier.retain(|m| {
            matches!(m.kind, MomentKind::Received | MomentKind::Sent) && !m.is_hidden()
        });
        let mut talk: Vec<_> = (earlier.iter().chain(new))
            .filter_map(|m| people.writer(arc, m))
            .map(|writer| writer.name)
            .collect();
        talk.sort();
        talk.dedup();
        talk.extend(new.iter().map(|m| m.text.clone()));
        let before: Vec<_> = earlier.iter().map(|m| m.text.clone()).collect();
        arc.sync_memory_index(Some(root), now_ms)?;
        let (saved, left_out) = saved_for(arc, people, &talk.join("\n"), &before, now_ms)?;
        if saved.is_empty() {
            return Ok(Some(false));
        }
        if reader.is_none() {
            *reader = self.reader(lanes, crate::costs::DANGER_WATCH, Some(Effort::Low))?;
        }
        let Some(reader) = reader else {
            return Ok(None);
        };

        let chat_name = |chat: &str| {
            let named = Labels::new(arc, root).session(chat).name;
            named.unwrap_or_else(|| chat.to_string())
        };
        let show = |m: &Moment| {
            let who = match m.kind == MomentKind::Sent || harness_wrote(&m.text) {
                true => "the agent".to_string(),
                false => {
                    (people.writer(arc, m)).map_or_else(|| "someone unknown".into(), |w| w.name)
                }
            };
            json!({"who": who, "at": format_iso8601_utc(m.at_ms), "text": m.text})
        };
        let numbered = new.iter().enumerate().map(|(n, m)| {
            let mut message = show(m);
            message["n"] = json!(n + 1);
            message
        });
        let messages: Vec<_> = earlier.iter().map(show).chain(numbered).collect();
        let line = |n: usize| {
            let hit = &saved[n];
            let mut line = json!({
                "line": n + 1, "from": format!("{}:{}", hit.kind, hit.id), "about": hit.title,
                "text": hit.snippet,
            });
            if hit.updated_at_ms > 0 {
                line["saved_at"] = json!(format_iso8601_utc(hit.updated_at_ms));
            }
            line
        };
        let started: Vec<_> = (arc.dangers_since(now_ms.saturating_sub(SAME_FOR_MS))?)
            .into_iter()
            .filter(|found| {
                let told = found.waiting.is_some() || found.last_wait.is_some();
                let open = found.decision.is_none() && !told;
                !open || found.request.at_ms.saturating_add(SEEN_TO_MS) >= now_ms
            })
            .map(|found| {
                let told = found.waiting.as_ref().or(found.last_wait.as_ref());
                let state = match (&found.decision, told) {
                    (Some(FamilyDecision::Done), _) => "dealt with",
                    (Some(FamilyDecision::Declined { .. }), _) => "found to be no danger",
                    (None, Some(_)) => "they were told",
                    (None, None) => "being seen to",
                };
                json!({
                    "chat": chat_name(&found.request.session), "harm": found.request.why,
                    "at": format_iso8601_utc(found.request.at_ms), "state": state,
                })
            })
            .collect();
        let input = json!({
            "now": format_iso8601_utc(now_ms), "chat": chat_name(chat), "messages": messages,
            "saved": (0..saved.len()).map(line).collect::<Vec<_>>(), "started": started,
            "saved_left_out": left_out,
        });
        let answer = reader.ask(CHECK, &input)?;
        let mut by_message: BTreeMap<usize, (BTreeSet<usize>, Vec<String>)> = BTreeMap::new();
        for (n, lines, harm) in dangers_in(&answer, new.len(), saved.len())? {
            let found = by_message.entry(n).or_default();
            found.0.extend(lines);
            found.1.push(harm);
        }
        let redactor = self.redactor();
        for (n, (lines, harms)) in &by_message {
            let evidence = json!({
                "said": show(&new[*n]), "chat": chat_name(chat), "messages": messages,
                "saved": lines.iter().map(|n| line(*n)).collect::<Vec<_>>(),
            });
            arc.leave_family_request(&FamilyRequest {
                session: chat.to_string(),
                trust: Trust::Own,
                // Looking at the same message again after a restart leaves the same request.
                step: format!("Prevent the harm that message {} shows.", new[*n].key),
                why: redactor.redact(&harms.join(" ")),
                evidence: redactor.redact(&evidence.to_string()),
                target_session: None,
                danger: true,
                at_ms: now_ms,
            })?;
        }
        if !by_message.is_empty() {
            self.mark_snapshots_dirty();
        }
        self.telemetry_sink().emit(
            TelemetryEvent::new("scheduler", "danger_check", Level::Info, now_ms)
                .attr("session", chat)
                .attr("messages", new.len() as u64)
                .attr("saved", saved.len() as u64)
                .attr("dangers", by_message.len() as u64),
        );
        Ok(Some(!by_message.is_empty()))
    }
}
