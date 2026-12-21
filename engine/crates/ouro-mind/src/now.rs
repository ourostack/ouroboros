//! The "now" board: a few lines in every turn's context about what the agent's other sessions
//! are doing, so separate sessions act as one being. It names the other turns in flight, the
//! last thing sent to each chat lately, and the promises coming due. The daemon reads it from its
//! journals; this module only renders it.

use crate::prompt::neutralize_turn_context_tags;

/// Most turns in flight shown.
pub const MAX_WORKING: usize = 3;
/// Most chats whose last send is shown.
pub const MAX_SENT: usize = 4;
/// Most promises shown.
pub const MAX_DUE: usize = 3;
/// Most people whose local time is shown.
pub const MAX_PEOPLE: usize = 3;
/// Most characters of quoted text on one line; longer text is cut and ends in `…`.
pub const QUOTE_CHARS: usize = 120;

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

/// The last message delivered to a chat.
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    pub rested: Vec<Rested>,
    pub due: Vec<Due>,
    pub held: Vec<Held>,
    /// The people the board mentions, in their own time: `Sam: Sun 20 Dec 6:30am, morning, ...`.
    pub people: Vec<String>,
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
        let mut out = vec![
            "now (your other sessions; you are one being, so don't repeat or contradict them):"
                .to_string(),
        ];
        for w in self.working.iter().take(MAX_WORKING) {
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
                line.push_str(&format!(": \"{}\"", quote(what)));
            }
            out.push(line);
        }
        for s in self.sent.iter().take(MAX_SENT) {
            out.push(format!(
                "- sent {} ago to {} by {}: \"{}\"",
                ago(s.ago_ms),
                clean(&s.chat),
                clean(&s.by),
                quote(&s.text)
            ));
        }
        for r in self.rested.iter().take(MAX_SENT) {
            out.push(format!(
                "- rested in {} {} ago: {}",
                clean(&r.chat),
                ago(r.ago_ms),
                quote(&r.reason)
            ));
        }
        for d in self.due.iter().take(MAX_DUE) {
            let when = if d.overdue { "overdue since" } else { "due" };
            out.push(format!(
                "- promise {when} {}: {} [{}]",
                d.day,
                quote(&d.title),
                clean(&d.id)
            ));
        }
        for h in &self.held {
            let titles: Vec<String> = h.titles.iter().take(MAX_DUE).map(|t| quote(t)).collect();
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
        for p in self.people.iter().take(MAX_PEOPLE) {
            out.push(format!("- {}", clean(p)));
        }
        Some(out.join("\n"))
    }
}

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

/// [`clean`], cut to [`QUOTE_CHARS`].
fn quote(s: &str) -> String {
    let flat = clean(s);
    if flat.chars().count() <= QUOTE_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(QUOTE_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_board_renders_nothing() {
        assert_eq!(NowBoard::default().render(), None);
    }

    #[test]
    fn renders_each_kind_in_one_bounded_line() {
        let board = NowBoard {
            rested: vec![],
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
            held: Vec::new(),
            people: Vec::new(),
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
                "- held for Ari: 4 items (t1; t2; t3); they go out when Ari is back, or at their time",
                "- held for Sam: 1 item (t1); going out now that Sam is back",
            ],
            "{text}"
        );
    }

    #[test]
    fn caps_each_section_and_says_time_coarsely() {
        let sent = |i: u64| Sent {
            chat: format!("c{i}"),
            by: "s".into(),
            text: "t".into(),
            ago_ms: i,
        };
        let board = NowBoard {
            sent: (0..10).map(sent).collect(),
            ..Default::default()
        };
        assert_eq!(board.render().unwrap().lines().count(), 1 + MAX_SENT);
        assert_eq!(ago(30_000), "<1m");
        assert_eq!(ago(3 * 3_600_000), "3h");
        assert_eq!(ago(3 * 86_400_000), "3d");
    }
}
