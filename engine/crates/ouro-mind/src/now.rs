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
}

/// An open promise that is coming due, or that nothing is keeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub id: String,
    pub title: String,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub day: Option<String>,
    pub overdue: bool,
    /// Why nothing is keeping it, or `None` while something is.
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
    /// The card or task doing it.
    pub kept_by: Option<String>,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub due: Option<String>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    pub rested: Vec<Rested>,
    pub asked: Vec<Asked>,
    pub due: Vec<Due>,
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
            && self.due.is_empty()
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
            if let Some(by) = &a.kept_by {
                line.push_str(&format!("; {} is doing it", clean(by)));
            }
            out.push(format!("{line} [{}]", clean(&a.id)));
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
        for p in &self.people {
            out.push(format!("- {}", clean(p)));
        }
        Some(out.join("\n"))
    }

    /// What the other sessions sent and why they rested, for a turn already running: `None` when
    /// there is nothing on it.
    pub fn render_news(&self) -> Option<String> {
        let said = self.said();
        (!said.is_empty()).then(|| {
            format!(
                "{NEWS_PREFIX} your other sessions did this since your last step; keep what they \
                 promised and don't repeat or contradict them:\n{}",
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
            format!(
                "- sent {} ago to {}{by}: \"{}\"",
                ago(s.ago_ms),
                self.named(&s.chat),
                self.quote(&s.text)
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

/// `s` on one line, cut to [`GIST_CHARS`].
fn gist(s: &str) -> String {
    let flat = clean(s);
    if flat.chars().count() <= GIST_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(GIST_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// What to do about the promises nothing is keeping.
const UNKEPT_NEXT: &str = "- a promise nothing is set to keep stays here until I `link` it to the \
     card or one-time task that keeps it, or `close` it with how it ended (track_promise)";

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
    fn what_someone_asked_shows_its_words_date_and_the_work_doing_it() {
        let board = NowBoard {
            asked: vec![Asked {
                id: "a1".into(),
                who: "Pat".into(),
                words: "book\nit".into(),
                done: 0,
                left: Vec::new(),
                kept_by: Some("trips/boat".into()),
                due: Some("2026-12-24".into()),
            }],
            ..Default::default()
        };
        let line = "- Pat asked: \"book it\"; due 2026-12-24; trips/boat is doing it [a1]";
        let text = board.render().unwrap();
        assert!(text.contains(line), "{text}");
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
