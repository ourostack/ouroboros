//! The "now" board: what the agent's other sessions are doing, in every turn's context and again
//! between its steps, so separate sessions act as one being. It names the other turns in flight,
//! what each chat was sent, and the promises coming due. The daemon reads it from its journals;
//! this module only renders it.

use crate::prompt::neutralize_turn_context_tags;

/// How much of another session's words a chat sees that anyone below Family can read. Those words
/// weren't for them, so it gets the gist; an all-Family chat reads them whole.
pub const GIST_CHARS: usize = 120;

/// A session, or a harness part that acted, by its id and as people know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub id: String,
    /// `imessage chat with Pat`; `None` where the id is all there is (`habit:heartbeat`).
    pub name: Option<String>,
}

impl Named {
    /// Its name, or its id where that is all there is.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

impl std::fmt::Display for Named {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{name} ({})", self.id),
            None => f.write_str(&self.id),
        }
    }
}

/// Another session's turn running now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Working {
    pub chat: Named,
    /// Who wrote the message it answers, when known.
    pub who: Option<String>,
    /// The message it answers, when known.
    pub what: Option<String>,
    pub running_ms: u64,
}

/// A message delivered to a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub chat: Named,
    /// The session that sent it, or what did (`a harness notice`).
    pub by: Named,
    pub text: String,
    pub ago_ms: u64,
    pub since: Option<Since>,
}

/// What is known about a sent message since. Only an answer to it shows that they saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// They have sent no message since.
    Nothing { who: String },
    /// The first message they have sent since, which may be about something else.
    Wrote {
        who: String,
        words: String,
        /// The transport's id for it, where it gave one.
        id: Option<String>,
        ago_ms: u64,
    },
    /// They replied to that very message, or reacted to it.
    Answered {
        who: String,
        reaction: Option<String>,
        ago_ms: u64,
    },
}

/// An open promise that is coming due, or that nothing is keeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub id: String,
    pub title: String,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub day: Option<String>,
    pub overdue: bool,
    /// Why it is mine to act on now, or `None` while something is keeping it.
    pub unkept: Option<String>,
}

/// Something a person asked for that isn't finished, in their own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub id: String,
    pub who: String,
    pub words: String,
    /// How many of its steps are done, and the ones that are not.
    pub done: usize,
    pub left: Vec<String>,
    /// The card or task it is on, or why nothing keeps it. What is live there is [`Work`].
    pub kept_by: Result<String, String>,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub due: Option<String>,
}

/// What is live on an open card or a task keeping an ask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Work {
    pub id: String,
    /// Time since the card's own `updated` stamp, if known.
    pub updated_ago_ms: Option<u64>,
    /// The sessions and tasks running on it now.
    pub running: Vec<String>,
    /// What will wake the agent for it, and in how long, where that has a time.
    pub wakes: Vec<(String, Option<u64>)>,
    /// The sessions that worked on it and ended with nothing set to wake them, and how long ago
    /// each last started a turn.
    pub ended: Vec<Ended>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub session: String,
    pub ago_ms: u64,
    /// Whether its last turn said nothing, which also completes: it may have left its job undone.
    pub silent: bool,
}

/// Something a person asked for or was promised that is done, with nothing to show they were told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Untold {
    pub id: String,
    pub who: String,
    pub words: String,
    /// The steps it was closed with still to do.
    pub left: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rested {
    pub chat: Named,
    pub reason: String,
    pub ago_ms: u64,
}

/// Older messages in a chat that the board counts instead of quoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub chat: Named,
    /// The journal key they are all before.
    pub until: String,
    pub count: usize,
}

/// Notes from the agent's other sessions that a chat has not read: it reads them when it next runs,
/// which may be only once the person writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub chat: Named,
    pub count: usize,
    pub oldest_ms: u64,
    /// The oldest one's id.
    pub oldest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    pub rested: Vec<Rested>,
    pub asked: Vec<Asked>,
    pub untold: Vec<Untold>,
    /// Where only Family reads: work keeping asks, and other open cards with nothing live.
    pub work: Vec<Work>,
    pub cards_unknown: bool,
    pub work_unknown: bool,
    pub remote_unknown: bool,
    /// The standing watches that name no card, so may cover any in `work`.
    pub unnamed: Vec<String>,
    pub due: Vec<Due>,
    pub waiting: Vec<Waiting>,
    /// The people the board mentions, in their own time: `Sam: Sun 20 Dec 6:30am, morning, ...`.
    pub people: Vec<String>,
    pub earlier: Vec<Earlier>,
    /// How far back the board reads, in hours.
    pub hours: u64,
    /// Cut other sessions' words to [`GIST_CHARS`].
    pub gist: bool,
}

impl NowBoard {
    pub fn is_empty(&self) -> bool {
        self.working.is_empty()
            && self.sent.is_empty()
            && self.rested.is_empty()
            && self.asked.is_empty()
            && self.untold.is_empty()
            && (self.gist || (self.work.is_empty() && !self.cards_unknown && !self.work_unknown))
            && self.due.is_empty()
            && self.waiting.is_empty()
    }

    /// The board as turn-context lines, or `None` when there is nothing on it.
    pub fn render(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut out = vec![format!(
            "now (your other sessions, last {}h; you are one being, so keep what they promised and \
             don't repeat or contradict them{}):",
            self.hours,
            // Someone below Family reads this chat.
            if self.gist {
                ""
            } else {
                "; peek_session reads any other window"
            }
        )];
        for w in &self.working {
            let mut line = format!("- in flight {}: {}", ago(w.running_ms), self.named(&w.chat));
            if w.who.is_some() || w.what.is_some() {
                line.push_str(", received");
            }
            if let Some(who) = &w.who {
                line.push_str(&format!(" from {}", clean(who)));
            }
            if let Some(what) = &w.what {
                line.push_str(&format!(": \"{}\"", self.quote(what)));
            }
            out.push(line);
        }
        out.extend(self.said());
        for a in &self.asked {
            let mut line = format!("- {} asked: \"{}\"", clean(&a.who), self.quote(&a.words));
            if !a.left.is_empty() {
                let left: Vec<String> = a.left.iter().map(|s| self.quote(s)).collect();
                line.push_str(&format!("; {} done, left: {}", a.done, left.join("; ")));
            }
            if let Some(due) = &a.due {
                line.push_str(&format!("; due {due}"));
            }
            match &a.kept_by {
                Ok(on) => line.push_str(&format!("; on {}", clean(on))),
                Err(why) => line.push_str(&format!("; {}", clean(why))),
            }
            out.push(format!("{line} [{}]", clean(&a.id)));
        }
        for u in &self.untold {
            let mut line = format!(
                "- done, not told: {}, \"{}\"",
                clean(&u.who),
                self.quote(&u.words)
            );
            if !u.left.is_empty() {
                let left: Vec<String> = u.left.iter().map(|s| self.quote(s)).collect();
                line.push_str(&format!("; closed with steps left: {}", left.join("; ")));
            }
            out.push(format!(
                "{line}; tell them, then `close` it with `told` [{}]",
                clean(&u.id)
            ));
        }
        if !self.gist {
            self.show_work(&mut out);
        }
        for d in &self.due {
            let when = match &d.day {
                Some(day) if d.overdue => format!("overdue since {day}"),
                Some(day) => format!("due {day}"),
                None => "with no date".into(),
            };
            let unkept = d.unkept.iter().map(|why| format!(", {}", clean(why)));
            out.push(format!(
                "- promise {when}{}: {} [{}]",
                unkept.collect::<String>(),
                gist(&d.title),
                clean(&d.id)
            ));
        }
        if self.due.iter().any(|d| d.unkept.is_some()) {
            out.push(UNKEPT_NEXT.into());
        }
        out.extend(self.waiting.iter().map(|w| {
            format!(
                "- {} from your other sessions, the oldest {} old, not read yet in {}, whose next \
                 turn reads them: peek_session {{\"session\": \"{}\", \"since\": \"{}\"}}",
                if w.count == 1 {
                    "1 note".into()
                } else {
                    format!("{} notes", w.count)
                },
                ago(w.oldest_ms),
                self.named(&w.chat),
                clean(&w.chat.id),
                clean(&w.oldest),
            )
        }));
        for p in &self.people {
            out.push(format!("- {}", clean(p)));
        }
        Some(out.join("\n"))
    }

    fn show_work(&self, out: &mut Vec<String>) {
        if self.cards_unknown {
            out.push("- some cards are unknown: I couldn't read the whole desk".into());
        }
        if self.work_unknown {
            out.push("- work on open cards is unknown: I couldn't read all tasks, watches or sessions. Look before starting one.".into());
            return;
        }
        let (mut idle, live): (Vec<_>, Vec<_>) = self.work.iter().partition(|w| w.idle());
        out.extend(live.iter().map(|w| format!("- on {}", w.line())));
        if idle.is_empty() {
            return;
        }
        if self.remote_unknown {
            out.push(
                "- watches on other machines are unknown: I couldn't confirm their latest notes"
                    .into(),
            );
        }
        // #3623 reported four idle cards. This lane chose four extra cards on 2026-12-25
        // to fit that case on one line; tentative, and never at the expense of an ask.
        const SHOWN: usize = 4;
        let asked: std::collections::HashSet<_> = self
            .asked
            .iter()
            .filter_map(|a| a.kept_by.as_deref().ok())
            .collect();
        idle.sort_by_key(|w| std::cmp::Reverse(w.updated_ago_ms));
        let mut shown = Vec::new();
        let mut extra = 0;
        for w in idle {
            if !asked.contains(w.id.as_str()) {
                extra += 1;
                if extra > SHOWN {
                    continue;
                }
            }
            shown.push(w.line());
        }
        if extra > SHOWN {
            shown.push(format!("{} more", extra - SHOWN));
        }
        let idle = shown.join("; ");
        let watches: Vec<String> = self
            .unnamed
            .iter()
            .map(|w| format!("\"{}\"", gist(w)))
            .collect();
        out.push(match watches.is_empty() {
            true => format!("{IDLE}{idle}"),
            false => format!(
                "{UNSURE}{}. Look before starting one: {idle}",
                watches.join(", ")
            ),
        });
    }

    /// What the other sessions sent and why they rested, for a turn already running: `None` when
    /// there is nothing on it.
    pub fn render_news(&self) -> Option<String> {
        let said = self.said();
        (!said.is_empty()).then(|| {
            format!(
                "{NEWS_PREFIX} background, not a message to answer: go on with this turn's own job. \
                 Your other sessions did this since your last step; keep what they promised and \
                 don't repeat or contradict them:\n{}",
                said.join("\n")
            )
        })
    }

    fn said(&self) -> Vec<String> {
        let sent = self.sent.iter().map(|s| {
            // A chat's own session sent it unless the line says who did.
            let by = if s.by == s.chat {
                String::new()
            } else {
                format!(" by {}", self.named(&s.by))
            };
            let since = s.since.iter().map(|s| format!("; {}", self.since(s)));
            format!(
                "- sent {} ago to {}{by}: \"{}\"{}",
                ago(s.ago_ms),
                self.named(&s.chat),
                self.quote(&s.text),
                since.collect::<String>()
            )
        });
        let rested = self.rested.iter().map(|r| {
            format!(
                "- rested in {} {} ago: {}",
                self.named(&r.chat),
                ago(r.ago_ms),
                self.quote(&r.reason)
            )
        });
        let earlier = self.earlier.iter().map(|e| {
            if self.gist {
                return format!("- {} earlier in {}", e.count, self.named(&e.chat));
            }
            let name = e.chat.name.as_ref();
            format!(
                "- {} earlier{}: peek_session {{\"session\": \"{}\", \"until\": \"{}\"}}",
                e.count,
                name.map(|n| format!(" in {}", clean(n)))
                    .unwrap_or_default(),
                clean(&e.chat.id),
                clean(&e.until)
            )
        });
        sent.chain(rested).chain(earlier).collect()
    }

    fn since(&self, since: &Since) -> String {
        match since {
            Since::Nothing { who } => format!(
                "no message from {} since, so not known to be seen",
                clean(who)
            ),
            Since::Wrote {
                who,
                words,
                id,
                ago_ms,
            } => {
                // Only Family can peek, and only they read a board that isn't the gist.
                let id = id.iter().filter(|_| !self.gist);
                format!(
                    "{} has written since, maybe about something else; first, {} ago: \"{}\"{}",
                    clean(who),
                    ago(*ago_ms),
                    self.quote(words),
                    id.map(|id| format!(" [{}]", clean(id))).collect::<String>()
                )
            }
            Since::Answered {
                who,
                reaction,
                ago_ms,
            } => {
                let how = match reaction {
                    Some(name) => format!("reacted \"{}\"", clean(name)),
                    None => "replied".into(),
                };
                format!("{} {how} to it {} ago", clean(who), ago(*ago_ms))
            }
        }
    }

    /// A session by name and id. The gist has no use for the id, which can be a phone number.
    fn named(&self, n: &Named) -> String {
        if self.gist {
            clean(n.label())
        } else {
            clean(&n.to_string())
        }
    }

    /// Another session's words on one line, whole unless this board gives the [`Self::gist`].
    fn quote(&self, s: &str) -> String {
        if self.gist { gist(s) } else { clean(s) }
    }
}

impl Work {
    pub fn idle(&self) -> bool {
        self.running.is_empty() && self.wakes.is_empty()
    }

    fn line(&self) -> String {
        let updated = (self.idle() && self.id.contains('/')).then(|| match self.updated_ago_ms {
            Some(ms) => format!("updated {} ago", ago(ms)),
            None => "last update unknown".into(),
        });
        let running = self
            .running
            .iter()
            .map(|r| format!("{} is running", gist(r)));
        let wakes = self.wakes.iter().map(|(what, when)| {
            let when = when.map(|ms| format!(" in {}", ago(ms)));
            format!("\"{}\" wakes me{}", gist(what), when.unwrap_or_default())
        });
        let ended: Vec<String> = self
            .ended
            .iter()
            .map(|e| {
                let said = if e.silent { ", without a word" } else { "" };
                format!("{} {} ago{said}", clean(&e.session), ago(e.ago_ms))
            })
            .collect();
        let ended = (!ended.is_empty()).then(|| {
            format!(
                "ended, and no watch or task names them: {}",
                ended.join(", ")
            )
        });
        let parts: Vec<String> = running.chain(wakes).chain(updated).chain(ended).collect();
        match parts.is_empty() {
            true => clean(&self.id),
            false => format!("{} ({})", clean(&self.id), parts.join("; ")),
        }
    }
}

/// Before the cards and tasks that have nothing live on them. It names what it can't see, so that
/// a lane working elsewhere isn't started twice.
const IDLE: &str = "- nothing I can see is set to wake me for these, and no session or task on this \
     machine is running on them (a lane elsewhere shows only once a watch names its card, so look \
     before starting one): ";

/// Before them when a watch that names no card may cover some.
const UNSURE: &str = "- I can't tell whether these are covered: no session or task on this machine \
     is running on them and no watch names them, but these watches name no card and may cover some: ";

/// `s` on one line, cut to [`GIST_CHARS`].
pub fn gist(s: &str) -> String {
    let flat = clean(s);
    if flat.chars().count() <= GIST_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(GIST_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// What to do about the promises nothing is keeping.
const UNKEPT_NEXT: &str = "- a promise stays here until I `link` it to the card or one-time task \
     that will keep it, or `close` it with how it ended (track_promise)";

/// How the news a running turn gets between steps starts.
pub const NEWS_PREFIX: &str = "[harness: now]";

/// `5m`, `2h`, `3d`: how long, coarse.
pub fn ago(ms: u64) -> String {
    let m = ms / 60_000;
    match m {
        0 => "<1m".into(),
        1..=59 => format!("{m}m"),
        60..=2879 => format!("{}h", m / 60),
        _ => format!("{}d", m / 1440),
    }
}

/// One line, look-alike harness tags made inert.
fn clean(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    neutralize_turn_context_tags(&flat).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: &str, name: Option<&str>) -> Named {
        Named {
            id: id.into(),
            name: name.map(str::to_string),
        }
    }

    fn club() -> Named {
        named("imessage:g1", Some("imessage group \"Book club\""))
    }

    #[test]
    fn an_empty_board_renders_nothing() {
        assert_eq!(NowBoard::default().render(), None);
    }

    #[test]
    fn idle_cards_alone_make_a_full_board_but_never_a_gist() {
        let board = NowBoard {
            work: vec![Work {
                id: "trips/ferry".into(),
                ..Work::default()
            }],
            ..NowBoard::default()
        };
        let text = board.render().unwrap_or_default();
        assert!(text.contains("look before starting one"), "{text}");
        assert!(text.contains("trips/ferry (last update unknown)"), "{text}");
        assert_eq!(board.render_news(), None);
        assert_eq!(
            NowBoard {
                gist: true,
                ..board
            }
            .render(),
            None
        );
    }

    #[test]
    fn an_incomplete_read_never_looks_like_an_empty_desk() {
        let mut board = NowBoard {
            cards_unknown: true,
            ..NowBoard::default()
        };
        assert!(board.render().unwrap().contains("some cards are unknown"));
        board.work.push(Work {
            id: "site/print".into(),
            updated_ago_ms: Some(14 * 3_600_000),
            ..Work::default()
        });
        board.remote_unknown = true;
        let text = board.render().unwrap();
        assert!(
            text.contains("watches on other machines are unknown"),
            "{text}"
        );
        assert!(text.contains("site/print (updated 14h ago)"), "{text}");
        board.work_unknown = true;
        let text = board.render().unwrap();
        assert!(
            text.contains("work on open cards is unknown") && !text.contains(IDLE),
            "{text}"
        );
        board.gist = true;
        assert_eq!(board.render(), None);
    }

    #[test]
    fn older_unasked_cards_never_hide_an_asks_ended_session() {
        let mut board = NowBoard {
            asked: vec![Asked {
                id: "a1".into(),
                who: "Pat".into(),
                words: "book it".into(),
                done: 0,
                left: Vec::new(),
                kept_by: Ok("trips/ferry".into()),
                due: None,
            }],
            work: vec![Work {
                id: "trips/ferry".into(),
                ended: vec![Ended {
                    session: "booking".into(),
                    ago_ms: 60_000,
                    silent: true,
                }],
                ..Work::default()
            }],
            ..NowBoard::default()
        };
        board.work.extend((1..=5).map(|n| Work {
            id: format!("site/page-{n}"),
            updated_ago_ms: Some(n * 3_600_000),
            ..Work::default()
        }));
        let text = board.render().unwrap();
        assert!(text.contains("booking 1m ago, without a word"), "{text}");
        assert!(text.contains("site/page-2 (updated 2h ago)"), "{text}");
        assert!(
            !text.contains("site/page-1") && text.ends_with("; 1 more"),
            "{text}"
        );
    }

    #[test]
    fn what_someone_asked_shows_its_words_date_and_what_is_live_on_it() {
        let ended = |session: &str, ago_ms, silent| Ended {
            session: session.into(),
            ago_ms,
            silent,
        };
        let work = |id: &str| Work {
            id: id.into(),
            ..Default::default()
        };
        let board = NowBoard {
            asked: vec![Asked {
                id: "a1".into(),
                who: "Pat".into(),
                words: "book\nit".into(),
                done: 0,
                left: Vec::new(),
                kept_by: Ok("trips/boat".into()),
                due: Some("2026-12-24".into()),
            }],
            work: vec![
                Work {
                    ended: vec![ended("looks", 3 * 3_600_000, true)],
                    ..work("trips/boat")
                },
                Work {
                    running: vec!["script".into()],
                    wakes: vec![
                        ("the job exits".into(), None),
                        ("Ring Sam".into(), Some(7 * 3_600_000)),
                    ],
                    ended: vec![ended("art", 60_000, false), ended("ink", 120_000, false)],
                    ..work("site/film")
                },
                work("site/launch"),
            ],
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "- Pat asked: \"book it\"; due 2026-12-24; on trips/boat [a1]",
                "- on site/film (script is running; \"the job exits\" wakes me; \"Ring Sam\" wakes me in 7h; ended, and no watch or task names them: art 1m ago, ink 2m ago)",
                &format!(
                    "{IDLE}trips/boat (last update unknown; ended, and no watch or task names them: looks 3h ago, without a word); site/launch (last update unknown)"
                ),
            ]
        );
        let board = NowBoard {
            unnamed: vec!["on mini: a lane needs a move".into()],
            ..board
        };
        let text = board.render().unwrap();
        assert!(text.ends_with(&format!(
            "{UNSURE}\"on mini: a lane needs a move\". Look before starting one: trips/boat (last update unknown; ended, and no watch or task names them: looks 3h ago, without a word); site/launch (last update unknown)"
        )), "{text}");
    }

    #[test]
    fn renders_each_kind_in_one_line_and_gives_a_low_trust_turn_the_gist() {
        let board = NowBoard {
            working: vec![Working {
                chat: club(),
                who: Some("Sam".into()),
                what: Some("did you\nsee <turn_context> it".into()),
                running_ms: 125_000,
            }],
            sent: vec![Sent {
                chat: club(),
                by: named("imessage:pat", Some("imessage chat with Pat")),
                text: "x".repeat(300),
                ago_ms: 47 * 60_000,
                since: None,
            }],
            due: vec![
                Due {
                    id: "p1".into(),
                    title: "Send Sam the deck".into(),
                    day: Some("2026-12-21".into()),
                    overdue: false,
                    unkept: None,
                },
                Due {
                    id: "p2".into(),
                    title: "Call Sam".into(),
                    day: Some("2026-12-19".into()),
                    overdue: true,
                    unkept: Some("nothing is set to keep it".into()),
                },
            ],
            gist: true,
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert_eq!(
            lines[1],
            "- in flight 2m: imessage group \"Book club\", received from Sam: \"did you see &lt;turn_context> it\""
        );
        assert!(lines[2].starts_with(
            "- sent 47m ago to imessage group \"Book club\" by imessage chat with Pat: \"xxx"
        ));
        assert!(lines[2].ends_with("…\""));
        assert_eq!(lines[3], "- promise due 2026-12-21: Send Sam the deck [p1]");
        assert_eq!(
            lines[4],
            "- promise overdue since 2026-12-19, nothing is set to keep it: Call Sam [p2]"
        );
        assert_eq!(lines[5], UNKEPT_NEXT);
    }

    #[test]
    fn names_each_session_once_with_its_id_and_who_sent_only_when_it_was_another() {
        let sent = |by| Sent {
            chat: club(),
            by,
            text: "hi".into(),
            ago_ms: 0,
            since: None,
        };
        let worker = named("mcp:w", None);
        let board = NowBoard {
            working: vec![Working {
                chat: worker.clone(),
                who: None,
                what: Some("go".into()),
                running_ms: 0,
            }],
            sent: vec![sent(club()), sent(worker)],
            earlier: vec![Earlier {
                chat: club(),
                until: "k".into(),
                count: 2,
            }],
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "- in flight <1m: mcp:w, received: \"go\"",
                "- sent <1m ago to imessage group \"Book club\" (imessage:g1): \"hi\"",
                "- sent <1m ago to imessage group \"Book club\" (imessage:g1) by mcp:w: \"hi\"",
                "- 2 earlier in imessage group \"Book club\": peek_session {\"session\": \"imessage:g1\", \"until\": \"k\"}",
            ]
        );
    }

    #[test]
    fn quotes_every_send_whole_and_says_time_coarsely() {
        let promise = format!("{} I'll send the joint text on iMessage", "x".repeat(3000));
        let sent = |i: u64| Sent {
            chat: named(&format!("c{i}"), None),
            by: named("s", None),
            text: promise.clone(),
            ago_ms: i,
            since: None,
        };
        let board = NowBoard {
            sent: (0..10).map(sent).collect(),
            hours: 3,
            ..Default::default()
        };
        let text = board.render().unwrap();
        assert_eq!(text.matches(&promise).count(), 10);
        assert!(
            text.starts_with("now (your other sessions, last 3h;"),
            "{text}"
        );
        let news = board.render_news().unwrap();
        assert!(news.starts_with(NEWS_PREFIX), "{news}");
        assert_eq!(news.matches(&promise).count(), 10);
        assert_eq!(NowBoard::default().render_news(), None);
        assert_eq!(ago(30_000), "<1m");
        assert_eq!(ago(3 * 3_600_000), "3h");
        assert_eq!(ago(3 * 86_400_000), "3d");
    }
}
