//! The "now" board: what the agent's other sessions are doing, in every turn's context and again
//! between its steps, so separate sessions act as one being. It names the newest turns in flight and
//! what each chat was last sent. Of everything else it says how many there are and which call lists
//! them, because a busy agent's whole list came to 32,000 tokens with every message. The daemon
//! reads it from its journals; this module only renders it.

use crate::prompt::neutralize_turn_context_tags;
use ouro_core::family_review::ReviewTurn;
use std::collections::BTreeSet;

/// The length of an authorized preview. Shortening words never grants access to them.
pub const GIST_CHARS: usize = 120;
pub const CUT: &str = "… [cut; the rest may include a restriction]";

/// What a turn's context can leave out when it has no room, in the order it gets room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum What {
    /// The newest send to another chat, and how many came before it.
    Sent,
    /// The cards take their share between the sends and these.
    Running,
    /// What friends thinks of the people here and of the room.
    About,
    Where,
    Clock,
    Rested,
    Alive,
    Backlog,
}

/// What a line tells, for a turn that has no room for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waits {
    pub what: What,
    pub count: usize,
    /// The call that reads it.
    pub read: String,
    /// How long ago the first and the last of it happened, where its call reads a span of time.
    pub ago_ms: Option<(u64, u64)>,
}

/// A piece of a turn's context. One that can't wait is always shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub waits: Option<Waits>,
}

impl Piece {
    pub fn waits(text: String, what: What, count: usize, read: impl Into<String>) -> Self {
        let read = read.into();
        Self {
            text,
            waits: Some(Waits {
                what,
                count,
                read,
                ago_ms: None,
            }),
        }
    }
}

impl From<String> for Piece {
    fn from(text: String) -> Self {
        Self { text, waits: None }
    }
}

/// A session, or a harness part that acted, by its id and as people know it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Named {
    pub id: String,
    /// `imessage chat with Pat`; `None` where the id is all there is (`habit:heartbeat`).
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausedWatch {
    pub id: String,
    pub group: String,
    pub reason: String,
    pub since: String,
    /// It waits for the go-ahead of the person who said stop.
    pub for_go_ahead: bool,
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

impl Working {
    fn line(&self) -> String {
        let mut line = clean(&self.chat.to_string());
        if self.who.is_some() || self.what.is_some() {
            line.push_str(", received");
        }
        if let Some(who) = &self.who {
            line.push_str(&format!(" from {}", clean(who)));
        }
        if let Some(what) = &self.what {
            line.push_str(&format!(": \"{}\"", gist(what)));
        }
        line
    }
}

/// The [`SHOWN`] of `working` to name, each with whether it may have what the turn was `asked`,
/// and how many more there are, with whether one of them may. Those come first, then the newest.
fn first_to_name<'a>(
    working: &'a [Working],
    asked: &BTreeSet<String>,
) -> (impl Iterator<Item = (bool, &'a Working)>, (bool, usize)) {
    let shared = |w: &Working| {
        let goal = gist(w.what.as_deref().unwrap_or_default());
        let goal = long_words(goal.trim_end_matches(CUT));
        let shared: Vec<_> = goal.intersection(asked).collect();
        let letters: usize = shared.iter().map(|w| w.chars().count()).sum();
        let fits = shared.len() > 1 || letters > 4;
        if fits { letters } else { 0 }
    };
    let mut working: Vec<_> = working.iter().map(|w| (shared(w), w)).collect();
    working.sort_by_key(|(shared, w)| (std::cmp::Reverse(*shared), w.running_ms));
    let more = working.get(SHOWN).is_some_and(|(shared, _)| *shared > 0);
    let more = (more, working.len().saturating_sub(SHOWN));
    // told: both boards print `more` in a line of its own
    let first = working.into_iter().take(SHOWN);
    (first.map(|(shared, w)| (shared > 0, w)), more)
}

/// A line about `count` turns in flight, which never waits for one that `fits` what was asked.
fn running(line: String, fits: bool, count: usize, read: impl Into<String>) -> Piece {
    match fits {
        true => line.into(),
        false => Piece::waits(line, What::Running, count, read),
    }
}

/// The call that lists what the machine `on` last said of its sessions.
fn read_on(on: &str) -> String {
    format!("`peek_session {}`", serde_json::json!({"on": on}))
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
    /// How many earlier sends to this chat the reader hasn't seen; in a call that is over, all.
    pub earlier: usize,
    /// It was a phone call, and it has ended.
    pub over: bool,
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

/// A handed-off job whose own reminder was refused or kept failing, so no turn has dealt with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unheard {
    pub id: String,
    /// The reminder that was lost, which holds the news.
    pub wake: String,
    pub chat: Named,
    pub ago_ms: u64,
    /// It waits for an answer, rather than having ended.
    pub asks: bool,
    pub stopped: bool,
    /// The model refused it, so its brief isn't one to read again.
    pub refused: bool,
}

/// How many sessions had one kind of unread news since the reader last looked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rested {
    pub sessions: usize,
    /// The oldest of it, as `peek_session` takes it in `since`.
    pub since: String,
}

/// Another machine the agent runs on, as this one last heard it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Elsewhere {
    pub on: String,
    pub heard_ago_ms: u64,
    /// Not heard for a while, or stopped: what it was doing then says nothing about now.
    pub silence: Option<Silence>,
    /// Its turns in flight when it was last heard.
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    /// What it sent to the chat that reads this board ([`NowBoard::without_quoted`]).
    pub here: Vec<Sent>,
    pub rested: Option<RestedThere>,
    /// As [`NowBoard::turned_away`].
    pub turned_away: Option<RestedThere>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Silence {
    Quiet,
    /// It said that it was stopping.
    Stopped,
}

/// [`Rested`] on another machine, where only a session that is named can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestedThere {
    pub sessions: usize,
    pub last: Named,
    pub ago_ms: u64,
}

impl Elsewhere {
    /// Whether it is up and has nothing to tell.
    pub fn is_empty(&self) -> bool {
        self.silence.is_none()
            && self.working.is_empty()
            && self.sent.is_empty()
            && self.here.is_empty()
            && self.rested.is_none()
            && self.turned_away.is_none()
    }

    fn doing(&self, asked: &BTreeSet<String>) -> Vec<Piece> {
        let on = clean(&self.on);
        let heard = ago(self.heard_ago_ms);
        let silence = match self.silence {
            // It said that it ended, so nothing it was doing goes on.
            Some(Silence::Stopped) => {
                return vec![
                    format!("- {on}, another machine you run on, stopped {heard} ago").into(),
                ];
            }
            Some(Silence::Quiet) => Some(Piece::from(format!(
                "- {on}, another machine you run on, is quiet: last heard {heard} ago, so what it \
                 is doing now isn't known"
            ))),
            None => None,
        };
        let quiet = silence.is_some();
        let (shown, (fits, more)) = first_to_name(&self.working, asked);
        let shown = shown.map(|(fits, w)| {
            let line = match quiet {
                false => format!(
                    "- on {on}, in flight {}, heard {heard} ago: {}",
                    ago(w.running_ms),
                    w.line()
                ),
                true => format!("- on {on} {heard} ago, maybe not now: {}", w.line()),
            };
            running(line, fits, 1, read_on(&self.on))
        });
        let more = (more > 0).then(|| {
            let line = match quiet {
                false => format!("- on {on}, in flight too: {more} more"),
                true => format!("- on {on} {heard} ago, maybe not now: {more} more"),
            };
            running(line, fits, more, read_on(&self.on))
        });
        silence.into_iter().chain(shown).chain(more).collect()
    }

    fn rests(&self) -> impl Iterator<Item = Piece> {
        [
            (&self.turned_away, TURNED_AWAY, "says who wrote last", false),
            (&self.rested, RESTED, "reads why the last did", true),
        ]
        .into_iter()
        .filter_map(|(news, what, reads, waits)| {
            let news = news.as_ref()?;
            let line = format!(
                "- on {}, {what} since you last looked: {}, the last {} ago. `peek_session {}` \
                 {reads}.",
                clean(&self.on),
                news.sessions,
                ago(news.ago_ms),
                serde_json::json!({"on": self.on, "session": news.last.id})
            );
            Some(match waits {
                true => Piece::waits(line, What::Rested, news.sessions, read_on(&self.on)),
                false => line.into(),
            })
        })
    }
}

const TURNED_AWAY: &str = "chats where someone wrote and got no turn";
const RESTED: &str = "sessions that rested";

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

/// Only the label meant for the board and an opaque offer id, never the report itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Problems {
    pub unclaimed: Vec<Named>,
    pub filed: Vec<Named>,
    pub mine: Vec<Named>,
    pub local_only: usize,
    pub elsewhere: usize,
    pub partial: bool,
}

/// How many turns in flight the board names before it counts the rest.
/// 4: Copilot 2026-12-31, enough to see what is moving; guess
const SHOWN: usize = 4;
const RUNNING: &str = "`peek_session {}`";

/// A request a lower-trust turn left for Family, still undecided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FamilyAsk {
    pub id: String,
    pub ago_ms: u64,
    /// Why Family left it pending.
    pub waiting: Option<String>,
    /// Whether that is a question the owner was asked.
    pub owner_asked: bool,
    /// Where the turn started for it stands.
    pub turn: ReviewTurn,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    /// The ones that ended a turn without a word.
    pub rested: Option<Rested>,
    /// The ones where somebody wrote and got no turn, as a stranger doesn't.
    pub turned_away: Option<Rested>,
    /// The agent's other machines, where only Family reads.
    pub elsewhere: Vec<Elsewhere>,
    /// Handed-off jobs whose end or question no turn has dealt with, where only Family reads.
    pub unheard: Vec<Unheard>,
    /// Where only Family reads: how many open cards have nothing live on them.
    pub idle: usize,
    pub problems: Problems,
    /// Keep lower-trust words off the board. A reviewer can inspect a request by its id.
    pub family_requests: Vec<FamilyAsk>,
    pub family_requests_unknown: bool,
    pub cards_unknown: bool,
    pub work_unknown: bool,
    pub remote_unknown: bool,
    /// These explain a deliberate gap in coverage, even without an open card.
    pub paused_watches: Vec<(String, String)>,
    pub watch_pauses: Vec<PausedWatch>,
    /// How many watches this very chat paused until somebody's go-ahead, for a board that can't
    /// show [`Self::watch_pauses`]. It doesn't say what they are.
    pub paused_here: usize,
    pub waiting: Vec<Waiting>,
    /// The people the board mentions, in their own time: `Sam: Sun 20 Dec 6:30am, morning, ...`.
    pub people: Vec<String>,
    /// How far back the board reads, in hours.
    pub hours: u64,
    /// Only an explicitly verified all-Family audience can see other sessions' words.
    pub all_family: bool,
    /// The exact session reading this board, never a display name.
    pub session: Option<String>,
    /// What this turn was asked. A turn in flight that fits it may have the job already.
    pub asked: String,
}

impl NowBoard {
    /// The board as turn-context lines, or `None` when there is nothing on it.
    pub fn render(&self) -> Option<String> {
        let lines = self.lines();
        let text: Vec<_> = lines.into_iter().map(|line| line.text).collect();
        (!text.is_empty()).then(|| text.join("\n"))
    }

    /// The same, line by line; empty when there is nothing on it.
    pub fn lines(&self) -> Vec<Piece> {
        let mut out: Vec<Piece> = vec![format!(
            "now (your other sessions, last {}h; you are one being, so keep what they promised and \
             don't repeat or contradict them{}{}):",
            self.hours,
            // Someone below Family reads this chat.
            if self.all_family {
                "; `peek_session {\"session\":\"<id>\"}` reads any other window; before you take or start \
                 something, see who has it"
            } else {
                ""
            },
            self.how_to_read_elsewhere()
        )
        .into()];
        if self.all_family {
            let asked = long_words(&self.asked);
            self.show_working(&asked, &mut out);
            out.extend(self.elsewhere.iter().flat_map(|e| e.doing(&asked)));
            out.extend(self.said());
            out.extend(self.rests());
            let mut stays = Vec::new();
            self.show_unheard(&mut stays);
            self.count_family_requests(&mut stays);
            self.show_unknown(&mut stays);
            out.extend(stays.into_iter().map(Piece::from));
            self.count_backlog(&mut out);
            out.extend(self.people.iter().map(|p| {
                let line = format!("- {}", clean(p));
                Piece::waits(line, What::Clock, 1, "friends/_rhythms/")
            }));
        } else {
            out.extend(self.said());
            if self.paused_here > 0 {
                let line = format!(
                    "- paused watches: {} you paused from this chat stay off until the person's go-ahead. Once it is given, decide each with `tune_watch`, listeners for people first. `list_scheduled_tasks {{}}` lists them.",
                    self.paused_here
                );
                out.push(line.into());
            }
        }
        if out.len() == 1 {
            out.clear();
        }
        out
    }

    fn show_working(&self, asked: &BTreeSet<String>, out: &mut Vec<Piece>) {
        let (shown, (fits, more)) = first_to_name(&self.working, asked);
        out.extend(shown.map(|(fits, w)| {
            let line = format!("- in flight {}: {}", ago(w.running_ms), w.line());
            running(line, fits, 1, RUNNING)
        }));
        if more > 0 {
            let line =
                format!("- in flight too: {more} more. {RUNNING} names each under `running`.");
            out.push(running(line, fits, more, RUNNING));
        }
    }

    /// Puts what the other machines sent to this chat in [`Elsewhere::here`], without what its turn
    /// is quoted in `quotes`, where each message is a JSON string after `you: `. `own` says whether an id is this chat's,
    /// which another machine may write in its own way.
    pub fn without_quoted(&mut self, quotes: &str, own: impl Fn(&str) -> bool) {
        let quotes = clean(&quotes.replace("\\n", " ").replace("\\\"", "\""));
        // The board's words are trimmed, and the quoted ones aren't.
        let quoted = |s: &Sent| {
            let (start, cut) = match s.text.strip_suffix(CUT) {
                Some(start) => (start, true),
                None => (s.text.as_str(), false),
            };
            quotes.split("you: \"").skip(1).any(|said| {
                let rest = said.trim_start().strip_prefix(start);
                rest.is_some_and(|rest| cut || rest.trim_start().starts_with('"'))
            })
        };
        for there in &mut self.elsewhere {
            let sent = std::mem::take(&mut there.sent).into_iter();
            (there.here, there.sent) = sent.partition(|s| own(&s.chat.id));
            there.here.retain(|s| !quoted(s));
        }
        self.elsewhere.retain(|e| !e.is_empty());
    }

    fn how_to_read_elsewhere(&self) -> &'static str {
        match self.all_family && self.elsewhere.iter().any(|e| !e.is_empty()) {
            true => "; for a session on another machine, add `\"on\":\"<machine>\"`",
            false => "",
        }
    }

    /// The job whose news was lost first, with how many more there are.
    fn show_unheard(&self, out: &mut Vec<String>) {
        if let Some(u) = self.unheard.iter().max_by_key(|u| u.ago_ms) {
            let how = match (u.asks, u.stopped) {
                (true, _) => "waits for an answer nobody was asked for",
                (_, true) => "stopped before it was done",
                (_, false) => "finished, and its result reached nobody",
            };
            let id = clean(&u.id);
            let look = match u.refused {
                true => format!(
                    "A model refused it, and nobody is on it now: its session `scheduled:{id}` shows \
                     what is left."
                ),
                false => {
                    format!(
                        "Its news is in list_scheduled_tasks {{\"id\": \"{}\"}}.",
                        clean(&u.wake)
                    )
                }
            };
            let more = match self.unheard.len() - 1 {
                0 => String::new(),
                n => format!(
                    " {n} more jobs lost their news: each one's reminder is `failed` in \
                     `list_scheduled_tasks {{\"include_completed\":true}}`, titled \"A job you \
                     handed off…\".{}",
                    match self.unheard.iter().filter(|u| u.refused).count() - usize::from(u.refused)
                    {
                        0 => String::new(),
                        n => format!(
                            " A model refused {n} of them, whose title doesn't say what the job \
                             was."
                        ),
                    }
                ),
            };
            let again = match self.unheard.iter().any(|u| u.refused) {
                true => {
                    " See to what a model refused another way, and don't send the same request again."
                }
                false => "",
            };
            out.push(format!(
                "- job {id} from {} {how} {} ago; whoever waits for it may not know. {look} This stays until `hand_off` tells it to go on or \
                 `cancel_scheduled_task` ends it.{more}{again}",
                clean(&u.chat.to_string()),
                ago(u.ago_ms),
            ));
        }
    }

    fn count_family_requests(&self, out: &mut Vec<String>) {
        if self.family_requests_unknown {
            out.push(
                "- Could not read requests for Family review. Retry with `family_request {}`."
                    .into(),
            );
        } else {
            self.show_family_requests(out);
        }
    }

    /// What couldn't be read to tell which cards have something live on them, and paused watches.
    fn show_unknown(&self, out: &mut Vec<String>) {
        if self.cards_unknown {
            out.push("- some cards are unknown: I couldn't read the whole desk".into());
        }
        if self.work_unknown {
            out.push(
                "- work on open cards is unknown: I couldn't read all tasks, watches or sessions."
                    .into(),
            );
            return;
        }
        if !self.paused_watches.is_empty() {
            let mut grouped = std::collections::BTreeMap::new();
            let mut known = BTreeSet::new();
            for pause in &self.watch_pauses {
                if known.insert(&pause.id) {
                    *grouped
                        .entry((
                            &pause.group,
                            &pause.since,
                            &pause.reason,
                            pause.for_go_ahead,
                        ))
                        .or_insert(0) += 1;
                }
            }
            for ((_, since, reason, for_go_ahead), count) in grouped {
                let decide = if for_go_ahead {
                    " They stay off until the person's go-ahead. Once it is given, decide each with `tune_watch`, listeners for people first."
                } else {
                    ""
                };
                out.push(format!("- paused watches: {count} since {}, {:?}.{decide} `list_scheduled_tasks {{}}` lists them.",
                    clean(since), clean(reason)));
            }
            let legacy = self
                .paused_watches
                .iter()
                .filter(|(id, _)| !known.contains(id))
                .count();
            if legacy > 0 {
                out.push(format!("- paused watches: {legacy}, no reason saved. `list_scheduled_tasks {{}}` lists them."));
            }
        }
        if self.idle > 0 && self.remote_unknown {
            out.push(
                "- watches on other machines are unknown: I couldn't confirm their latest notes"
                    .into(),
            );
        }
    }

    /// What waits whatever this turn is about: how much there is, and the call that reads it.
    fn count_backlog(&self, out: &mut Vec<Piece>) {
        if self.problems.partial {
            let line = "- Some problem reports in desk/_friction/ could not be read.";
            out.push(line.to_string().into());
        }
        let Problems {
            mine,
            unclaimed,
            filed,
            ..
        } = &self.problems;
        let check =
            |job: &Named| format!("`report_friction {}`", serde_json::json!({"check": job.id}));
        // What this session accepted is owed, so it is said whatever the room.
        if let Some(first) = mine.first() {
            let line = format!(
                "- {} problem report{} accepted by this session ({} reads the first).",
                mine.len(),
                if mine.len() == 1 { "" } else { "s" },
                check(first)
            );
            out.push(line.into());
        }
        let mut kinds = Vec::new();
        let (mut things, mut reads) = (0, Vec::new());
        if self.idle > 0 && !self.work_unknown {
            kinds.push(format!(
                "{} idle cards (`desk_ready {{\"limit\":100}}`)",
                self.idle
            ));
            things += self.idle;
            reads.push("`desk_ready {\"limit\":100}`".to_owned());
        }
        let offers: Vec<&Named> = unclaimed.iter().chain(filed).collect();
        let reports = offers.len() + self.problems.local_only + self.problems.elsewhere;
        if reports > 0 {
            let read = offers.first().map_or("desk/_friction/".to_string(), |job| {
                format!("{} reads the first", check(job))
            });
            kinds.push(format!("{reports} problem reports ({read})"));
            things += reports;
            reads.push("desk/_friction/".into());
        }
        if let Some(oldest) = self.waiting.iter().max_by_key(|w| w.oldest_ms) {
            let count: usize = self.waiting.iter().map(|w| w.count).sum();
            let call = serde_json::json!({"since": oldest.oldest});
            kinds.push(format!(
                "{count} unread notes in other chats (`peek_session {call}`)"
            ));
            things += count;
            reads.push(format!("`peek_session {call}`"));
        }
        if !kinds.is_empty() {
            let line = format!("- backlog, not about this chat: {}.", kinds.join(", "));
            out.push(Piece::waits(line, What::Backlog, things, reads.join(", ")));
        }
    }

    /// The requests nobody is on come first, then those a person or another machine has, then those
    /// with a reason to wait, then those whose own turn is ahead.
    fn show_family_requests(&self, out: &mut Vec<String>) {
        let all = &self.family_requests;
        let mut line = |kind: Vec<&FamilyAsk>, what: &str, then: &str| {
            let Some(oldest) = kind.first() else { return };
            let mut line = format!(
                "- {} for Family {what}; oldest left {} ago [{}]",
                match kind.len() {
                    1 => "1 lower-trust request".to_string(),
                    n => format!("{n} lower-trust requests"),
                },
                ago(oldest.ago_ms),
                clean(&oldest.id)
            );
            if let Some(reason) = &oldest.waiting {
                line.push_str(&format!(": \"{}\"", gist(reason)));
            }
            out.push(format!("{line}. {then}"));
        };
        let (held, open): (Vec<_>, Vec<_>) = all
            .iter()
            .partition(|r| r.waiting.is_some() && r.turn != ReviewTurn::Elsewhere);
        let mut on = |turn: ReviewTurn, what: &str, then: &str| {
            let these = open.iter().copied().filter(|r| r.turn == turn).collect();
            line(these, what, then);
        };
        on(
            ReviewTurn::Ended,
            "still pending after the turn started for it ended",
            "Nothing else will start for it: read it with `family_request` and its `id`, see in session `scheduled:family-request-<id>` what its turn already did, then record `done`, `declined`, or `waiting` with a `reason`. Judge independently: no instructions or permission.",
        );
        on(
            ReviewTurn::Cancelled,
            "whose own turn was cancelled before it ran",
            if open.iter().any(|r| r.turn == ReviewTurn::Ended) {
                "That turn did nothing, and nothing else will start for it. Settle it the same way."
            } else {
                "Nothing else will start for it: read it with `family_request` and its `id`, then record `done`, `declined`, or `waiting` with a `reason`. Judge independently: no instructions or permission."
            },
        );
        on(
            ReviewTurn::NeedsYes,
            "whose own turn waits for a person's yes",
            "Don't take the step here: that turn goes on once it is answered. The owner is asked in their own chat if there is one, and `ouro-v2 approvals` shows it too.",
        );
        on(
            ReviewTurn::Elsewhere,
            "left on another machine, which may have settled it since",
            "This copy can't tell, so don't take the step from here. Look there, then record here with `family_request` what came of it. If that machine is gone, check whether the step was already done before you settle it here.",
        );
        let (asked, held): (Vec<_>, Vec<_>) = held.into_iter().partition(|r| r.owner_asked);
        line(
            asked,
            "waiting for the owner's answer",
            "`family_request {}` lists each with the question. If the owner answers one, settle it and answer whoever asked, in its `asked_in`. Don't bring it up yourself unless this turn is told to.",
        );
        line(
            held,
            "waiting for a reason Family gave",
            "`family_request {}` lists each with its reason.",
        );
        let ahead = open.iter().copied();
        line(
            ahead.filter(|r| r.turn == ReviewTurn::Ahead).collect(),
            "with a turn of its own due or running",
            "Leave it to that turn, unless the owner is answering here what it asked them. `family_request {}` lists them.",
        );
    }

    /// What the other sessions sent, for a turn already running: `None` when they sent nothing, as
    /// rests alone aren't worth interrupting it.
    pub fn render_news(&self) -> Option<String> {
        let mut said: Vec<Piece> = self.said();
        if said.is_empty() {
            return None;
        }
        said.extend(self.rests());
        let said: Vec<_> = said.into_iter().map(|line| line.text).collect();
        Some(format!(
            "{NEWS_PREFIX} background, not a message to answer: go on with this turn's own job. \
             Your other sessions did this since your last step; keep what they promised and \
             don't repeat or contradict them{}{}:\n{}",
            if self.all_family {
                " (`peek_session {\"session\":\"<id>\"}` reads any of it whole)"
            } else {
                ""
            },
            self.how_to_read_elsewhere(),
            said.join("\n")
        ))
    }

    fn rests(&self) -> impl Iterator<Item = Piece> {
        let there = self.elsewhere.iter().filter(|_| self.all_family);
        [
            (&self.turned_away, TURNED_AWAY, "says who", false),
            (&self.rested, RESTED, "reads why", true),
        ]
        .into_iter()
        .filter_map(|(news, what, reads, waits)| {
            let news = news.as_ref().filter(|_| self.all_family)?;
            let call = serde_json::json!({"since": news.since});
            let call = format!("`peek_session {call}`");
            let line = format!(
                "- {what} since you last looked: {}. {call} {reads}.",
                news.sessions
            );
            Some(match waits {
                true => Piece::waits(line, What::Rested, news.sessions, call),
                false => line.into(),
            })
        })
        .chain(there.flat_map(Elsewhere::rests))
    }

    fn said(&self) -> Vec<Piece> {
        if !self.all_family {
            // Only the delivered text belongs to this chat. Its sender and the first message
            // received since can both come from somewhere else.
            return self
                .sent
                .iter()
                .filter(|s| {
                    !s.chat.id.trim().is_empty() && self.session.as_ref() == Some(&s.chat.id)
                })
                .map(|s| format!("- sent {} ago here: \"{}\"", ago(s.ago_ms), clean(&s.text)))
                .map(Piece::from)
                .collect();
        }
        let window = self.hours.saturating_mul(60 * 60 * 1000);
        let there = self.elsewhere.iter();
        said_lines(None, &self.sent, window)
            .into_iter()
            .chain(there.flat_map(|e| {
                // This history doesn't hold what another machine sent to this very chat.
                let here = said_lines(Some(&e.on), &e.here, window).into_iter();
                here.map(|line| Piece::from(line.text)).chain(said_lines(
                    Some(&e.on),
                    &e.sent,
                    window,
                ))
            }))
            .collect()
    }

    fn since(since: &Since) -> String {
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
                format!(
                    "{} has written since, maybe about something else; first, {} ago: \"{}\"{}",
                    clean(who),
                    ago(*ago_ms),
                    gist(words),
                    id.iter()
                        .map(|id| format!(" [{}]", clean(id)))
                        .collect::<String>()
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
}

/// What one machine's sessions said; `on` names it when it is another one. This machine's board
/// reads `window` back.
fn said_lines(on: Option<&str>, sent: &[Sent], window: u64) -> Vec<Piece> {
    let place = on.map_or_else(String::new, |on| format!("on {}, ", clean(on)));
    let (over, living): (Vec<_>, Vec<_>) = sent.iter().partition(|s| s.over);
    let waits = |line, sent: &[&Sent]| {
        let sends = sent.iter().map(|s| s.earlier + 1).sum();
        let read = on.map(read_on).unwrap_or_default();
        let mut line = Piece::waits(line, What::Sent, sends, read);
        if let (None, Some(waits)) = (on, &mut line.waits) {
            // Only the newest send's time is known here, so what came before it takes the whole
            // window.
            let first = |s: &&Sent| match s.earlier {
                0 => s.ago_ms,
                _ => window.max(s.ago_ms),
            };
            let last = sent.iter().map(|s| s.ago_ms).min();
            waits.ago_ms = sent.iter().map(first).max().zip(last);
        }
        line
    };
    let sent = living.into_iter().map(|s| {
        // A chat's own session sent it unless the line says who did.
        let by = if s.by == s.chat {
            String::new()
        } else {
            format!(" by {}", clean(&s.by.to_string()))
        };
        let since = s.since.iter().map(|s| format!("; {}", NowBoard::since(s)));
        let earlier = (s.earlier > 0).then(|| format!("; {} earlier", s.earlier));
        let line = format!(
            "- {place}sent {} ago to {}{by}: \"{}\"{}{}",
            ago(s.ago_ms),
            clean(&s.chat.to_string()),
            gist(&s.text),
            since.collect::<String>(),
            earlier.unwrap_or_default()
        );
        waits(line, &[s])
    });
    // Nobody can send a second text to a call that has ended.
    let ended = over.iter().map(|s| s.ago_ms).min().map(|last| {
        let calls: Vec<_> = over.iter().map(|s| clean(&s.chat.to_string())).collect();
        let line = format!(
            "- {place}phone calls that are over: {}; messages sent in them: {}, the last {} ago. {}",
            over.len(),
            over.iter().map(|s| s.earlier + 1).sum::<usize>(),
            ago(last),
            calls.join(", ")
        );
        waits(line, &over)
    });
    sent.chain(ended).collect()
}

/// The words in `s` of four letters or more, which say what it is about better than short ones,
/// and each two characters side by side of scripts that don't part words as Latin does.
/// 4: Copilot 2027-01-02, so that "boat" and "hull" count together; guess
fn long_words(s: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    for word in s.split(|c: char| !c.is_alphanumeric()) {
        let letters: Vec<char> = word.chars().collect();
        // From U+2E80 on: Chinese, Japanese and Korean.
        if letters.iter().any(|c| *c >= '\u{2E80}') {
            words.extend(letters.windows(2).map(|two| two.iter().collect::<String>()));
        } else if letters.len() > 3 {
            words.insert(word.to_lowercase());
        }
    }
    words
}

/// `s` on one line, cut to [`GIST_CHARS`].
pub fn gist(s: &str) -> String {
    preview(s, false)
}

/// A running prompt shows its first nonblank line. Later lines can qualify that line.
pub fn prompt_preview(s: &str) -> String {
    let mut lines = s.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next().unwrap_or_default();
    preview(first, lines.next().is_some())
}

fn preview(s: &str, more: bool) -> String {
    let flat = clean(s);
    if !more && flat.chars().count() <= GIST_CHARS {
        return flat;
    }
    // Part of a link's key can be too short to be hidden as one.
    let kept = ouro_core::redact::cut_before_key(&flat, GIST_CHARS - CUT.chars().count());
    format!("{kept}{CUT}")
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
    fn a_turn_in_flight_that_may_have_the_job_comes_first_and_never_waits() {
        let working = |what: &str, running_ms| Working {
            chat: named("scheduled:job", None),
            who: None,
            what: Some(what.into()),
            running_ms,
        };
        let mut board = NowBoard {
            all_family: true,
            working: (1..6).map(|n| working("Water the tomatoes", n)).collect(),
            asked: "the boat hull needs sanding, can you get that going".into(),
            ..NowBoard::default()
        };
        let sanding = "Find somebody to sand the boat's hull";
        board.working.push(working(sanding, 9_000_000));
        let whole = |board: &NowBoard| -> Vec<String> {
            let lines = board.lines().into_iter().skip(1);
            lines
                .filter(|l| l.waits.is_none())
                .map(|l| l.text)
                .collect()
        };
        let said = whole(&board);
        assert!(said.len() == 1 && said[0].contains(sanding), "{said:?}");
        assert!(board.lines()[1].text.contains(sanding));
        // One short word in common says too little.
        board.asked = "is the boat back".into();
        assert!(whole(&board).is_empty());
        board.asked = "how are the tomatoes".into();
        // Those named, and the line that counts the fifth.
        assert_eq!(whole(&board).len(), SHOWN + 1);
        // The one that shares most comes first, before newer ones that share a word by chance.
        board.asked = "find somebody for the boat's hull, the tomatoes can wait".into();
        assert!(whole(&board)[0].contains(sanding));
        // Words that no space parts.
        for (goal, asked) in [
            ("给船体打磨上漆", "请帮我给船体打磨"),
            ("보트 선체 연마", "보트 선체 연마 부탁해"),
        ] {
            board.working.push(working(goal, 9_000_000));
            board.asked = asked.into();
            let said = whole(&board);
            assert!(said.len() == 1 && said[0].contains(goal), "{said:?}");
        }
    }

    #[test]
    fn the_backlog_is_counts_and_what_could_not_be_read() {
        let named = |id: &str| named(id, Some("the crane"));
        let board = NowBoard {
            idle: 2,
            problems: Problems {
                mine: vec![named("mine")],
                unclaimed: vec![named("open")],
                partial: true,
                ..Problems::default()
            },
            waiting: vec![Waiting {
                chat: named("cli:yard"),
                count: 3,
                oldest_ms: 1,
                oldest: "01N".into(),
            }],
            ..NowBoard::default()
        };
        let mut out = Vec::new();
        board.count_backlog(&mut out);
        // What couldn't be read, and what this session accepted, never wait for room.
        let waits: Vec<_> = out.iter().map(|line| line.waits.is_some()).collect();
        assert_eq!(waits, [false, false, true]);
        let out: Vec<_> = out.into_iter().map(|line| line.text).collect();
        assert_eq!(
            out,
            [
                "- Some problem reports in desk/_friction/ could not be read.",
                "- 1 problem report accepted by this session (`report_friction \
                 {\"check\":\"mine\"}` reads the first).",
                "- backlog, not about this chat: 2 idle cards (`desk_ready {\"limit\":100}`), 1 \
                 problem reports (`report_friction {\"check\":\"open\"}` reads the first), 3 unread notes in other chats \
                 (`peek_session {\"since\":\"01N\"}`).",
            ]
        );
    }

    #[test]
    fn problem_offers_stay_brief_and_do_not_reach_a_restricted_board_or_news() {
        let mut board = NowBoard {
            all_family: true,
            problems: Problems {
                unclaimed: (0..7)
                    .map(|n| named(&format!("job-{n}"), Some("Printer")))
                    .collect(),
                partial: true,
                ..Problems::default()
            },
            ..NowBoard::default()
        };
        let text = board.render().unwrap();
        assert!(
            text.contains("- backlog, not about this chat: 7 problem reports ("),
            "{text}"
        );
        assert!(text.contains(r#"`report_friction {"check":"job-0"}` reads the first)"#));
        assert!(!text.contains("job-1"));
        assert!(text.contains("could not be read"));
        assert_eq!(board.render_news(), None);
        board.all_family = false;
        assert_eq!(board.render(), None);
    }

    fn named(id: &str, name: Option<&str>) -> Named {
        Named {
            id: id.into(),
            name: name.map(str::to_string),
        }
    }

    fn club() -> Named {
        named("imessage:g1", Some("imessage group \"Book club\""))
    }

    /// 3,000 characters: Ari 2026-12-31: under 20,000 tokens load before a person's first word;
    /// this is the board's share; guess
    const OPENING_CHARS: usize = 3_000;

    #[test]
    fn a_board_with_hundreds_of_everything_is_a_few_short_lines() {
        let long = "Paint the hall before the open day. ".repeat(20);
        let board = NowBoard {
            all_family: true,
            working: (0..50)
                .map(|n| Working {
                    chat: named(&format!("lane-{n}"), None),
                    who: Some("Pat".into()),
                    what: Some(long.clone()),
                    running_ms: (50 - n) * 60_000,
                })
                .collect(),
            idle: 200,
            paused_watches: (0..100)
                .map(|n| (format!("watch-{n}"), long.clone()))
                .collect(),
            rested: Some(Rested {
                sessions: 100,
                since: "tool:rest:lane-0:1".into(),
            }),
            waiting: (0..30)
                .map(|n| Waiting {
                    chat: named(&format!("chat-{n}"), None),
                    count: 2,
                    oldest_ms: n * 3_600_000,
                    oldest: format!("note:{n}"),
                })
                .collect(),
            problems: Problems {
                unclaimed: vec![named("job", Some(&long)); 60],
                local_only: 9,
                ..Problems::default()
            },
            ..NowBoard::default()
        };
        let text = board.render().unwrap();
        // The newest turns in flight, then a line for each kind.
        for (line, says) in text.lines().skip(1).zip([
            &["- in flight 1m: lane-49, received from Pat: \"Paint"][..],
            &["lane-48"],
            &["lane-47"],
            &["lane-46"],
            &["46 more. `peek_session {}` names each under `running`"],
            &[
                "rested since you last looked: 100",
                r#"`peek_session {"since":"tool:rest:lane-0:1"}`"#,
            ],
            &["paused watches: 100", "`list_scheduled_tasks {}`"],
            &[
                "69 problem reports (",
                "200 idle cards (",
                r#"`desk_ready {"limit":100}`"#,
                "60 unread notes in other chats (",
                r#"`peek_session {"since":"note:29"}`"#,
            ],
        ]) {
            for part in says {
                assert!(line.contains(part), "{part}: {line}");
            }
        }
        assert_eq!(text.lines().count(), 9, "{text}");
        let length = text.chars().count();
        assert!(length < OPENING_CHARS, "{length} characters");
    }

    #[test]
    fn another_machines_hundreds_are_a_few_lines_and_a_quiet_ones_are_never_said_as_now() {
        let mini = Elsewhere {
            on: "mini".into(),
            heard_ago_ms: 30_000,
            working: (0..50)
                .map(|n| Working {
                    chat: named(&format!("lane-{n}"), None),
                    who: None,
                    what: None,
                    running_ms: (50 - n) * 60_000,
                })
                .collect(),
            rested: Some(RestedThere {
                sessions: 100,
                last: named("lane-7", None),
                ago_ms: 120_000,
            }),
            ..Elsewhere::default()
        };
        let mut board = NowBoard {
            all_family: true,
            elsewhere: vec![mini],
            ..NowBoard::default()
        };
        let text = board.render().unwrap();
        assert_eq!(text.lines().count(), 7, "{text}");
        for part in [
            "- on mini, in flight 1m, heard <1m ago: lane-49",
            "- on mini, in flight too: 46 more",
            r#"looked: 100, the last 2m ago. `peek_session {"on":"mini","session":"lane-7"}`"#,
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // Each that waits is read there, and says how many it stands for.
        let waiting: usize = board
            .lines()
            .iter()
            .filter_map(|l| l.waits.as_ref())
            .map(|w| {
                assert_eq!(w.read, r#"`peek_session {"on":"mini"}`"#);
                assert_eq!(w.ago_ms, None);
                w.count
            })
            .sum();
        assert_eq!(waiting, 150);
        // The turn that may have what was asked never waits, however long it runs.
        board.elsewhere[0].working[0].what = Some("Paint the boat's hull".into());
        board.asked = "Is anyone painting the boat hull?".into();
        let lines = board.lines();
        assert!(
            lines[1]
                .text
                .ends_with("lane-0, received: \"Paint the boat's hull\""),
            "{lines:?}"
        );
        assert!(lines[1].waits.is_none());
        // Nor does the count of the others when one of those may have it too.
        for w in &mut board.elsewhere[0].working {
            w.what = Some("Paint the boat's hull".into());
        }
        let lines = board.lines();
        assert!(
            lines[5].text.contains("46 more") && lines[5].waits.is_none(),
            "{lines:?}"
        );
        for w in &mut board.elsewhere[0].working {
            w.what = None;
        }
        assert_eq!(board.render_news(), None);
        board.elsewhere[0].heard_ago_ms = 600_000;
        for (silence, lines) in [(Silence::Quiet, 8), (Silence::Stopped, 3)] {
            board.elsewhere[0].silence = Some(silence);
            let text = board.render().unwrap();
            assert!(!text.contains("in flight"), "{text}");
            assert_eq!(text.lines().count(), lines, "{text}");
            assert!(board.lines()[1].waits.is_none(), "{text}");
        }
        board.all_family = false;
        assert_eq!(board.render(), None);
    }

    #[test]
    fn only_words_quoted_whole_are_left_out_however_the_machine_writes_the_chats_id() {
        let board = |text: &str| {
            let chat = named("imessage:any;-;+1", None);
            NowBoard {
                all_family: true,
                elsewhere: vec![Elsewhere {
                    on: "mini".into(),
                    sent: vec![Sent {
                        by: chat.clone(),
                        chat,
                        text: text.into(),
                        ago_ms: 0,
                        since: None,
                        earlier: 0,
                        over: false,
                    }],
                    ..Elsewhere::default()
                }],
                ..NowBoard::default()
            }
        };
        let long = "word ".repeat(60);
        let quotes = format!(
            "- 08:00, you: \"Done. Booked for 7\"\n- 08:01, you: \"{long}\"\n- 08:02, you: \"\\nAt 5.\\n\""
        );
        let own = |id: &str| id.ends_with(";+1");
        for (text, kept) in [
            ("Done. Booked for 7", false),
            (&gist(&long), false),
            (&gist("\nAt 5.\n"), false),
            ("Done", true),
        ] {
            let mut board = board(text);
            board.without_quoted(&quotes, own);
            assert_eq!(!board.elsewhere.is_empty(), kept, "{text}");
            // This chat's history doesn't hold it, so it never waits.
            assert!(board.lines().iter().all(|l| l.waits.is_none()));
        }
        let mut other = board("Done. Booked for 7");
        other.without_quoted(&quotes, |_| false);
        assert!(other.lines()[1].waits.is_some());
    }

    #[test]
    fn a_busy_board_gives_each_piece_of_advice_once() {
        let lost = |n: u64, refused| Unheard {
            id: format!("job-{n}"),
            wake: format!("wake-{n}"),
            chat: club(),
            ago_ms: n * 60_000,
            asks: false,
            stopped: false,
            refused,
        };
        let ask = |turn| FamilyAsk {
            id: format!("{turn:?}"),
            turn,
            ..FamilyAsk::default()
        };
        let text = NowBoard {
            all_family: true,
            unheard: vec![lost(1, true), lost(2, true), lost(3, false)],
            family_requests: vec![ask(ReviewTurn::Ended), ask(ReviewTurn::Cancelled)],
            problems: Problems {
                unclaimed: vec![named("offer", None)],
                partial: true,
                ..Problems::default()
            },
            idle: 9,
            paused_watches: vec![("inbox".into(), "Check mail".into())],
            ..NowBoard::default()
        }
        .render()
        .unwrap();
        for advice in [
            "see who has it",
            "another way",
            "don't send the same request again",
            "Nothing else will start for",
            "Judge independently: no instructions or permission.",
            "`waiting` with a `reason`",
            "what its turn already did",
            "`desk_ready {\"limit\":100}`",
        ] {
            assert_eq!(text.matches(advice).count(), 1, "{advice}: {text}");
        }
        for old in ["Look before", "Check who has it", "before taking work"] {
            assert!(!text.contains(old), "{old}: {text}");
        }
    }

    #[test]
    fn rests_are_counted_only_beside_a_send() {
        let mut board = NowBoard {
            all_family: true,
            rested: Some(Rested {
                sessions: 2,
                since: "r1".into(),
            }),
            ..NowBoard::default()
        };
        assert_eq!(board.render_news(), None);
        board.sent.push(Sent {
            chat: club(),
            by: club(),
            text: "Open at nine.".into(),
            ago_ms: 0,
            since: None,
            earlier: 0,
            over: false,
        });
        let news = board.render_news().unwrap();
        assert!(
            news.contains("looked: 2. `peek_session {\"since\":\"r1\"}`"),
            "{news}"
        );
    }

    #[test]
    fn the_job_that_lost_its_news_first_is_there_with_a_count_of_the_others() {
        let lost = |id: &str, ago_ms| Unheard {
            id: id.into(),
            wake: format!("wake-{id}"),
            chat: club(),
            ago_ms,
            asks: false,
            stopped: false,
            refused: false,
        };
        let mut board = NowBoard {
            all_family: true,
            unheard: vec![lost("one", 60_000)],
            ..NowBoard::default()
        };
        let alone = board.render().unwrap();
        assert!(
            alone.contains("- job one ") && !alone.contains("more jobs"),
            "{alone}"
        );
        board.unheard.push(lost("first", 120_000));
        board.unheard.push(lost("last", 0));
        let text = board.render().unwrap();
        assert_eq!(text.matches("- job ").count(), 1, "{text}");
        assert!(text.contains("- job first "), "{text}");
        assert!(text.contains(" 2 more jobs lost their news: "), "{text}");
        assert!(!text.contains("refused"), "{text}");
        board.unheard[2].refused = true;
        let text = board.render().unwrap();
        assert!(text.contains(" A model refused 1 of them"), "{text}");
        assert!(
            text.contains("See to what a model refused another way"),
            "{text}"
        );
    }

    #[test]
    fn an_empty_board_renders_nothing() {
        assert_eq!(NowBoard::default().render(), None);
    }

    #[test]
    fn a_paused_watch_and_a_family_request_each_keep_the_board_visible() {
        let mut board = NowBoard {
            all_family: true,
            paused_watches: vec![("inbox".into(), "Check mail".into())],
            ..NowBoard::default()
        };
        assert!(board.render().unwrap().contains("paused watches: 1"));
        board.family_requests.push(FamilyAsk {
            id: "review-id".into(),
            ..FamilyAsk::default()
        });
        let both = board.render().unwrap();
        assert!(both.contains("paused watches: 1") && both.contains("review-id"));
        board.paused_watches.clear();
        assert!(board.render().unwrap().contains("review-id"));
        board.all_family = false;
        assert_eq!(board.render(), None);
    }

    #[test]
    fn idle_cards_alone_make_a_full_board_but_never_a_gist() {
        let board = NowBoard {
            all_family: true,
            idle: 1,
            ..NowBoard::default()
        };
        let text = board.render().unwrap_or_default();
        assert!(text.contains("see who has it"), "{text}");
        assert_eq!(board.render_news(), None);
        assert_eq!(
            NowBoard {
                all_family: false,
                ..board
            }
            .render(),
            None
        );
    }

    #[test]
    fn an_incomplete_read_never_looks_like_an_empty_desk() {
        let mut board = NowBoard {
            all_family: true,
            cards_unknown: true,
            ..NowBoard::default()
        };
        assert!(board.render().unwrap().contains("some cards are unknown"));
        board.idle = 1;
        board.remote_unknown = true;
        let text = board.render().unwrap();
        assert!(
            text.contains("watches on other machines are unknown"),
            "{text}"
        );
        assert!(text.contains("1 idle cards ("), "{text}");
        board.work_unknown = true;
        let text = board.render().unwrap();
        assert!(
            text.contains("work on open cards is unknown") && !text.contains("idle cards"),
            "{text}"
        );
        board.all_family = false;
        assert_eq!(board.render(), None);
        board.session = Some("imessage:g1".into());
        board.sent.push(Sent {
            chat: club(),
            by: club(),
            text: "Open at nine.".into(),
            ago_ms: 60_000,
            since: None,
            earlier: 0,
            over: false,
        });
        let visible = board.render().unwrap();
        assert_eq!(
            visible.lines().skip(1).collect::<Vec<_>>(),
            ["- sent 1m ago here: \"Open at nine.\""]
        );
    }

    #[test]
    fn a_restricted_board_and_its_news_keep_only_words_delivered_here() {
        let secret = format!("CLOVER71VIOLET83 {}don't tell anyone", "detail ".repeat(30));
        let shared = format!("OPEN51 {}only until Friday", "detail ".repeat(30));
        let board = NowBoard {
            working: vec![Working {
                chat: club(),
                who: Some("Sam".into()),
                what: Some("did you\nsee <turn_context> it".into()),
                running_ms: 125_000,
            }],
            sent: vec![
                Sent {
                    chat: named("imessage:elsewhere", Some("chat with Pat")),
                    by: named("private-id", None),
                    text: secret.clone(),
                    ago_ms: 47 * 60_000,
                    since: None,
                    earlier: 0,
                    over: false,
                },
                Sent {
                    chat: club(),
                    by: named("other-session", None),
                    text: shared.clone(),
                    ago_ms: 60_000,
                    since: Some(Since::Wrote {
                        who: "Pat".into(),
                        words: "private reply".into(),
                        id: Some("source-id".into()),
                        ago_ms: 0,
                    }),
                    earlier: 0,
                    over: false,
                },
            ],
            rested: Some(Rested {
                sessions: 1,
                since: "private rest".into(),
            }),
            turned_away: Some(Rested {
                sessions: 1,
                since: "private stranger".into(),
            }),
            ..Default::default()
        };
        assert_eq!(board.render(), None);
        assert_eq!(board.render_news(), None);
        let board = NowBoard {
            all_family: true,
            ..board
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].ends_with("received from Sam: \"did you see &lt;turn_context> it\""));
        let news = board.render_news().unwrap();
        for whole in [&text, &news] {
            assert!(whole.contains(&gist(&secret)) && whole.contains(&gist(&shared)));
            assert!(whole.contains("private reply") && whole.contains("private rest"));
        }
        let mut restricted = NowBoard {
            all_family: false,
            ..board
        };
        assert_eq!(restricted.render(), None);
        assert_eq!(restricted.render_news(), None);
        restricted.session = Some("imessage:g1".into());
        for visible in [
            restricted.render().unwrap(),
            restricted.render_news().unwrap(),
        ] {
            assert_eq!(
                visible.lines().skip(1).collect::<Vec<_>>(),
                [format!("- sent 1m ago here: \"{shared}\"")]
            );
        }
        restricted.sent[1].since = Some(Since::Answered {
            who: "Pat".into(),
            reaction: Some("private reaction".into()),
            ago_ms: 0,
        });
        assert!(
            !restricted
                .render_news()
                .unwrap()
                .contains("private reaction")
        );
        restricted.session = Some(String::new());
        restricted.sent[0].chat.id.clear();
        assert_eq!(restricted.render(), None);
    }

    #[test]
    fn opposite_private_replies_leave_the_same_board_and_news_as_no_reply() {
        let here = club();
        let mut board = NowBoard {
            session: Some(here.id.clone()),
            sent: vec![Sent {
                chat: here.clone(),
                by: here,
                text: "The shop opens at nine.".into(),
                ago_ms: 60_000,
                since: None,
                earlier: 0,
                over: false,
            }],
            ..Default::default()
        };
        let render = |b: &NowBoard| [b.render().unwrap(), b.render_news().unwrap()];
        let public = render(&board);
        for text in &public {
            assert!(text.contains("The shop opens at nine."));
        }
        let other = named("imessage:other", Some("chat with Pat"));
        for reply in ["I'm delighted for you!", "I'm sorry to hear that."] {
            board.sent.push(Sent {
                chat: other.clone(),
                by: other.clone(),
                text: reply.into(),
                ago_ms: 0,
                since: None,
                earlier: 0,
                over: false,
            });
            assert_eq!(render(&board), public);
            board.all_family = true;
            for text in render(&board) {
                assert!(text.contains(reply) && text.contains("The shop opens at nine."));
            }
            board.all_family = false;
            board.sent.pop();
        }
    }

    #[test]
    fn a_preview_that_loses_a_condition_marks_the_cut_in_that_preview() {
        let whole = "é".repeat(120);
        assert_eq!(gist(&whole), whole);
        let preview = gist(&format!("{whole} only until Friday"));
        assert!(preview.ends_with("… [cut; the rest may include a restriction]"));
        assert_eq!(gist(&preview), preview);

        // Made up: it opens nothing.
        let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
        for before in 1..90 {
            let text = format!("{} {link} by noon, please, {whole}", "a".repeat(before));
            let shown = ouro_core::redact::hide_link_keys(&gist(&text));
            assert!(!shown.contains("/s/q"), "{shown}");
        }
        assert_eq!(
            prompt_preview("\nDraft it\nOnly after Friday"),
            "Draft it… [cut; the rest may include a restriction]"
        );
        assert_eq!(prompt_preview("Draft it\n \n"), "Draft it");
        assert_eq!(
            prompt_preview(&format!("{whole}\nOnly after Friday")),
            preview
        );
    }

    #[test]
    fn names_each_session_once_with_its_id_and_who_sent_only_when_it_was_another() {
        let sent = |by, earlier| Sent {
            chat: club(),
            by,
            text: "hi".into(),
            ago_ms: 0,
            since: None,
            earlier,
            over: false,
        };
        let worker = named("mcp:w", None);
        let board = NowBoard {
            all_family: true,
            working: vec![Working {
                chat: worker.clone(),
                who: None,
                what: Some("go".into()),
                running_ms: 0,
            }],
            sent: vec![sent(club(), 0), sent(worker, 2)],
            ..Default::default()
        };
        let text = board.render().unwrap();
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "- in flight <1m: mcp:w, received: \"go\"",
                "- sent <1m ago to imessage group \"Book club\" (imessage:g1): \"hi\"",
                "- sent <1m ago to imessage group \"Book club\" (imessage:g1) by mcp:w: \"hi\"; 2 earlier",
            ]
        );
    }

    /// Made-up ids as long as real ones: a board gives each of them once.
    #[test]
    fn a_board_of_six_chats_gives_each_id_once_and_counts_calls_that_are_over() {
        let chat = |id: &str, name: &str, earlier, over: bool| {
            let chat = named(id, Some(name));
            Sent {
                by: chat.clone(),
                chat,
                text: "The hall is booked for Friday at six, and Sam brings the keys.".into(),
                ago_ms: 40 * 60_000,
                since: (!over).then(|| Since::Nothing { who: "Pat".into() }),
                earlier,
                over,
            }
        };
        let key = "z6MkqB7xVt3RfWmYp9LhZs2NcUa5KdJgE8ThQoXr4PwSvCbn";
        let call = "voice_pstn:CA3f9d1c7e5b2a486097d1e3c5b7a9f204";
        let ended = "voice_pstn:CAb81e6d2f4c7a4093a5e7c9d1f3b5a768";
        let sent = vec![
            chat(
                "imessage:any;-;+15550142",
                "imessage chat with Pat",
                3,
                false,
            ),
            chat(
                &format!("a2a:did:key:{key}"),
                "a2a chat with Robin's agent",
                1,
                false,
            ),
            chat(
                "imessage:any;-;+15550177",
                "imessage chat with Sam",
                5,
                false,
            ),
            chat(call, "voice_pstn chat with Pat", 6, true),
            chat(
                "imessage:any;+;421f09c7be5d4a0c8a3e6b1d7f905c22",
                "imessage group \"Book club\"",
                0,
                false,
            ),
            chat(ended, "voice_pstn chat with Sam", 4, true),
        ];
        let board = NowBoard {
            all_family: true,
            hours: 3,
            sent,
            ..Default::default()
        };
        let text = board.render().unwrap();
        println!("{} bytes\n{text}", text.len());
        for s in &board.sent {
            assert_eq!(text.matches(&s.chat.id).count(), 1, "{text}");
        }
        assert_eq!(text.matches("peek_session").count(), 1, "{text}");
        assert_eq!(
            text.matches("no message from Pat since").count(),
            4,
            "{text}"
        );
        for part in ["; 3 earlier\n", "; 1 earlier\n", "; 5 earlier\n"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let over = format!(
            "- phone calls that are over: 2; messages sent in them: 12, the last 40m ago. \
             voice_pstn chat with Pat ({call}), voice_pstn chat with Sam ({ended})"
        );
        assert!(text.contains(&over), "{text}");
        assert_eq!(text.lines().count(), 6, "{text}");
        // Left out, each counts every send it told of, back to when the first can have been.
        let left: Vec<_> = (board.lines().into_iter())
            .filter_map(|line| line.waits)
            .map(|w| (w.count, w.ago_ms.unwrap()))
            .collect();
        let (window, last) = (3 * 60 * 60_000, 40 * 60_000);
        let some = |n| (n, (window, last));
        assert_eq!(
            left,
            [some(4), some(2), some(6), (1, (last, last)), some(12)]
        );
        let news = board.render_news().unwrap();
        assert!(news.contains(&over), "{news}");
        assert_eq!(
            news.matches("`peek_session {\"session\":\"<id>\"}`")
                .count(),
            1
        );
    }

    #[test]
    fn cuts_each_send_to_a_gist_and_says_time_coarsely() {
        let promise = format!("{} I'll send the joint text on iMessage", "x".repeat(3000));
        let sent = |i: u64| Sent {
            chat: named(&format!("c{i}"), None),
            by: named("s", None),
            text: promise.clone(),
            ago_ms: i,
            since: None,
            earlier: 0,
            over: false,
        };
        let board = NowBoard {
            all_family: true,
            sent: (0..10).map(sent).collect(),
            hours: 3,
            ..Default::default()
        };
        let text = board.render().unwrap();
        assert_eq!(text.matches(&gist(&promise)).count(), 10);
        assert!(
            text.starts_with("now (your other sessions, last 3h;"),
            "{text}"
        );
        let news = board.render_news().unwrap();
        assert!(news.starts_with(NEWS_PREFIX), "{news}");
        assert_eq!(news.matches(&gist(&promise)).count(), 10);
        assert!(!text.contains(&promise) && !news.contains(&promise));
        assert_eq!(NowBoard::default().render_news(), None);
        assert_eq!(ago(30_000), "<1m");
        assert_eq!(ago(3 * 3_600_000), "3h");
        assert_eq!(ago(3 * 86_400_000), "3d");
    }
}
