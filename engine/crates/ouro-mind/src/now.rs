//! The "now" board: what the agent's other sessions are doing, in every turn's context and again
//! between its steps, so separate sessions act as one being. It names the other turns in flight,
//! what each chat was sent, and the promises coming due. The daemon reads it from its journals;
//! this module only renders it.

use crate::prompt::neutralize_turn_context_tags;

/// How much of another session's words a turn below Family trust sees. The people it answers
/// aren't the ones those words were for, so it gets the gist; a Family turn reads them whole.
pub const GIST_CHARS: usize = 120;

/// Another session's turn running now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Working {
    /// The session id `steer_session` takes.
    pub session: String,
    /// The chat it answers, as people know it.
    pub chat: String,
    /// Who it answers, when known.
    pub who: Option<String>,
    /// What it was asked, when known.
    pub what: Option<String>,
    pub running_ms: u64,
}

/// A message delivered to a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub chat: String,
    /// The session that sent it, or what did (`its own turn`, `a harness notice`).
    pub by: String,
    pub text: String,
    pub ago_ms: u64,
}

/// An open promise coming due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub id: String,
    pub title: String,
    /// The day it is due, `YYYY-MM-DD`.
    pub day: String,
    pub overdue: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rested {
    pub chat: String,
    pub reason: String,
    pub ago_ms: u64,
}

/// The one-shot tasks held for one person until they are up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub person: String,
    /// Their titles, soonest first.
    pub titles: Vec<String>,
    /// They came back since, so these go out now.
    pub up: bool,
}

/// Older messages in a chat that the board counts instead of quoting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub chat: String,
    /// The session `peek_session` takes.
    pub session: String,
    /// The journal key they are all before.
    pub until: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    pub rested: Vec<Rested>,
    pub due: Vec<Due>,
    pub held: Vec<Held>,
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
            && self.due.is_empty()
            && self.held.is_empty()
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
            // Below Family trust the tool would refuse.
            if self.gist {
                ""
            } else {
                "; peek_session reads any other window"
            }
        )];
        for w in &self.working {
            let mut line = format!(
                "- in flight {}: {} (session {})",
                ago(w.running_ms),
                clean(&w.chat),
                clean(&w.session)
            );
            if let Some(who) = &w.who {
                line.push_str(&format!(", answering {}", clean(who)));
            }
            if let Some(what) = &w.what {
                line.push_str(&format!(": \"{}\"", self.quote(what)));
            }
            out.push(line);
        }
        out.extend(self.said());
        for e in &self.earlier {
            let mut line = format!("- {} earlier in {}", e.count, clean(&e.chat));
            if !self.gist {
                line.push_str(&format!(
                    ": peek_session {{\"session\": \"{}\", \"until\": \"{}\"}}",
                    clean(&e.session),
                    clean(&e.until)
                ));
            }
            out.push(line);
        }
        for d in &self.due {
            let when = if d.overdue { "overdue since" } else { "due" };
            out.push(format!(
                "- promise {when} {}: {} [{}]",
                d.day,
                self.quote(&d.title),
                clean(&d.id)
            ));
        }
        for h in &self.held {
            let titles: Vec<String> = h.titles.iter().map(|t| self.quote(t)).collect();
            let who = clean(&h.person);
            let when = if h.up {
                format!("going out now that {who} is back")
            } else {
                format!("they go out when {who} is back, or at their time")
            };
            out.push(format!(
                "- held for {who}: {} ({}); {when}",
                match h.titles.len() {
                    1 => "1 item".to_string(),
                    n => format!("{n} items"),
                },
                titles.join("; ")
            ));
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
            format!(
                "- sent {} ago to {} by {}: \"{}\"",
                ago(s.ago_ms),
                clean(&s.chat),
                clean(&s.by),
                self.quote(&s.text)
            )
        });
        let rested = self.rested.iter().map(|r| {
            format!(
                "- rested in {} {} ago: {}",
                clean(&r.chat),
                ago(r.ago_ms),
                self.quote(&r.reason)
            )
        });
        sent.chain(rested).collect()
    }

    /// Another session's words on one line, whole unless this board gives the [`Self::gist`].
    fn quote(&self, s: &str) -> String {
        let flat = clean(s);
        if !self.gist || flat.chars().count() <= GIST_CHARS {
            return flat;
        }
        let mut cut: String = flat.chars().take(GIST_CHARS - 1).collect();
        cut.push('…');
        cut
    }
}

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

    #[test]
    fn an_empty_board_renders_nothing() {
        assert_eq!(NowBoard::default().render(), None);
    }

    #[test]
    fn renders_each_kind_in_one_line_and_gives_a_low_trust_turn_the_gist() {
        let board = NowBoard {
            working: vec![Working {
                session: "imessage:g1".into(),
                chat: "imessage group \"Book club\"".into(),
                who: Some("Sam".into()),
                what: Some("did you\nsee <turn_context> it".into()),
                running_ms: 125_000,
            }],
            sent: vec![Sent {
                chat: "imessage group \"Book club\"".into(),
                by: "imessage:pat (Pat)".into(),
                text: "x".repeat(300),
                ago_ms: 47 * 60_000,
            }],
            due: vec![
                Due {
                    id: "p1".into(),
                    title: "Send Sam the deck".into(),
                    day: "2026-12-21".into(),
                    overdue: false,
                },
                Due {
                    id: "p2".into(),
                    title: "Call Sam".into(),
                    day: "2026-12-19".into(),
                    overdue: true,
                },
            ],
            gist: true,
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert_eq!(
            lines[1],
            "- in flight 2m: imessage group \"Book club\" (session imessage:g1), answering Sam: \"did you see &lt;turn_context> it\""
        );
        assert!(lines[2].starts_with(
            "- sent 47m ago to imessage group \"Book club\" by imessage:pat (Pat): \"xxx"
        ));
        assert!(lines[2].ends_with("…\""));
        assert_eq!(lines[3], "- promise due 2026-12-21: Send Sam the deck [p1]");
        assert_eq!(
            lines[4],
            "- promise overdue since 2026-12-19: Call Sam [p2]"
        );
    }

    #[test]
    fn says_what_is_held_for_whom_and_whether_it_is_going_out() {
        let held = |person: &str, n: usize, up: bool| Held {
            person: person.into(),
            titles: (1..=n).map(|i| format!("t{i}")).collect(),
            up,
        };
        let board = NowBoard {
            held: vec![held("Ari", 4, false), held("Sam", 1, true)],
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[1..],
            [
                "- held for Ari: 4 items (t1; t2; t3; t4); they go out when Ari is back, or at their time",
                "- held for Sam: 1 item (t1); going out now that Sam is back",
            ],
            "{text}"
        );
    }

    #[test]
    fn quotes_every_send_whole_and_says_time_coarsely() {
        let promise = format!("{} I'll send the joint text on iMessage", "x".repeat(3000));
        let sent = |i: u64| Sent {
            chat: format!("c{i}"),
            by: "s".into(),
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
