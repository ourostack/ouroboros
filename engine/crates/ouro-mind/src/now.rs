//! The "now" board: what the agent's other sessions are doing, in every turn's context and again
//! between its steps, so separate sessions act as one being. It names the other turns in flight,
//! what each chat was sent, and the promises coming due. The daemon reads it from its journals;
//! this module only renders it.

use crate::prompt::neutralize_turn_context_tags;
use ouro_core::family_review::ReviewTurn;

/// The length of an authorized preview. Shortening words never grants access to them.
pub const GIST_CHARS: usize = 120;
pub const CUT: &str = "… [cut; the rest may include a restriction]";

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
    pub friend_id: Option<String>,
    pub title: String,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub day: Option<String>,
    pub overdue: bool,
    /// Why it is mine to act on now, or `None` while something is keeping it.
    pub unkept: Option<String>,
    /// The card or task keeping it.
    pub on: Option<String>,
}

/// Something a person asked for that isn't finished, in their own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub id: String,
    pub friend_id: String,
    pub who: String,
    pub words: String,
    /// How many of its steps are done, and the ones that are not.
    pub done: usize,
    pub left: Vec<Step>,
    pub paused: bool,
    /// The card or task it is on, or why nothing keeps it. What is live there is [`Work`].
    pub kept_by: Result<String, String>,
    /// The day it is due, `YYYY-MM-DD`, when it has one.
    pub due: Option<String>,
    /// It is overdue, or due within days.
    pub soon: bool,
    /// It was asked in the chat that reads the board.
    pub here: bool,
}

/// A step keeps its original position even when the others are done or have the same words. A tick
/// belongs to the ask; the state and evidence of the work belong to the card's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub number: usize,
    pub text: String,
    /// The live work that names this step. `running ` starts a task or watch at
    /// work now. Family only.
    pub by: Vec<String>,
    pub row: Option<CardRow>,
    /// It is only in words, and the card it is on is gone, cancelled or can't be read.
    pub lost: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardRow {
    pub id: String,
    pub state: RowState,
    /// Its card can't be read, or was cancelled.
    pub gone: bool,
    /// Its card is paused, so nobody on it is no surprise.
    pub paused: bool,
    pub evidence: Option<String>,
    pub needs_notice: bool,
    /// What it says it waits for.
    pub wait: Option<RowWait>,
}

/// How what a row waits for stood when it was last checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowWait {
    For(String),
    /// All of it has happened: what, and when.
    Over(String),
    /// Why it can't be checked.
    Unknown(String),
    /// It is only in words, for the agent to judge.
    Words,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowState {
    Missing,
    Unreadable,
    Recorded(String),
}

impl Step {
    /// Live work names it, and it needs nothing from the agent. A row that can't be read, a wait
    /// that is over or can't be checked, and a wait with nobody on it all leave it uncovered. Live
    /// work judges a wait that is only in words.
    fn held(&self) -> bool {
        !self.by.is_empty()
            && !self.lost
            && self.row.as_ref().is_none_or(|row| {
                let done = |state: &str| matches!(state, "delivered" | "dropped");
                match &row.state {
                    RowState::Missing => !row.gone,
                    RowState::Unreadable => false,
                    RowState::Recorded(state) => {
                        !done(state)
                            && !row.needs_notice
                            && !matches!(row.wait, Some(RowWait::Over(_) | RowWait::Unknown(_)))
                    }
                }
            })
    }

    /// A step with no row to read has only its words and who has it.
    fn label(&self) -> String {
        let text = clean(&self.text);
        match &self.row {
            Some(row) if !row.id.ends_with(&format!("#{}", self.text)) => {
                format!("#{} {text} (no row {})", self.number, clean(&row.id))
            }
            None if self.lost => {
                format!(
                    "#{} {text} (can't check its card's Steps table)",
                    self.number
                )
            }
            _ => format!("#{} {text}", self.number),
        }
    }

    /// What the card's row says of it, or `None` with no row to read.
    fn detail(&self, unknown: bool) -> Option<String> {
        let row = self.row.as_ref()?;
        let mut prefix = format!("  #{} ", self.number);
        if !row.id.ends_with(&format!("#{}", self.text)) {
            prefix.push_str(&format!("{} on ", clean(&self.text)));
        }
        let state = match &row.state {
            RowState::Missing => return None,
            RowState::Unreadable => "row unknown; check the card's Steps table",
            RowState::Recorded(state) => state,
        };
        let mut line = format!("{prefix}{}: {state}", clean(&row.id));
        if row.state == RowState::Unreadable {
            if !self.by.is_empty() {
                line.push_str(&format!("; {}", clean(&self.by.join(", "))));
            }
            return Some(line);
        }
        if state == "delivered" {
            line.push_str("; check the result, then tick with `step` and tell them");
        } else if state == "dropped" {
            line.push_str("; check what they still need");
        } else if let Some(RowWait::Over(what)) = &row.wait {
            // A watch or task set for later doesn't cover it: what it waited for is here now.
            let (mut running, mut set) = (Vec::new(), Vec::new());
            for by in &self.by {
                if let Some(now) = by.strip_prefix("running ") {
                    running.push(now);
                } else if by.starts_with("session ") || by.starts_with("job ") {
                    running.push(by);
                } else {
                    set.push(by.as_str());
                }
            }
            line.push_str(&format!(
                "; what this waited for has happened: {}. ",
                clean(what)
            ));
            if running.is_empty() && unknown {
                line.push_str(
                    "Coverage unknown: check that nobody is on it, then do what comes next",
                );
            } else if running.is_empty() {
                line.push_str("Do what comes next and update the row");
            } else {
                line.push_str(&format!(
                    "On it: {}. Check that it does what comes next",
                    clean(&running.join(", "))
                ));
            }
            if !set.is_empty() {
                line.push_str(&format!("; still set: {}", clean(&set.join(", "))));
            }
        } else {
            let waits = matches!(row.wait, Some(RowWait::For(_)));
            if !self.by.is_empty() {
                line.push_str(&format!("; {}", clean(&self.by.join(", "))));
            } else if unknown {
                line.push_str("; coverage unknown");
            } else if !waits && !row.paused {
                line.push_str("; nobody linked");
            }
            if let Some(RowWait::For(what) | RowWait::Unknown(what)) = &row.wait {
                line.push_str(&format!("; waits for {}", clean(what)));
            } else if row.wait == Some(RowWait::Words) {
                line.push_str("; only you can tell whether its wait is over");
            }
        }
        if let Some(evidence) = &row.evidence {
            line.push_str(&format!("; evidence: {}", gist(evidence)));
        }
        if row.needs_notice {
            line.push_str("; note on the card with task_update that a person asked for this row");
        }
        Some(line)
    }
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
    pub friend_id: String,
    pub who: String,
    pub words: String,
    /// The steps it was closed with still to do.
    pub left: Vec<String>,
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
    /// Whether its chat got a fixed line about it; `None` when that isn't known or it has none.
    pub told: Option<bool>,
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

// #3623 reported four idle cards. This lane chose four extra cards on 2026-12-25
// to fit that case on one line; tentative, and never at the expense of an ask.
// Use the same brief preview for reported problems (#3712).
const SHOWN: usize = 4;

/// With more open asks than this, the board shortens the ones with something live on every step.
/// 8: Copilot 2026-12-31, a few asks read well in full and #5659's board had 117; guess, not measured
const ASKS_IN_FULL: usize = 8;

/// What the board left to `track_promise list`.
#[derive(Default)]
struct Left {
    /// By who asked.
    asks: std::collections::BTreeMap<String, usize>,
    steps: usize,
    wakes: usize,
}

impl Left {
    fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        let asks: usize = self.asks.values().sum();
        if asks > 0 {
            let who: Vec<String> = self
                .asks
                .iter()
                .map(|(who, n)| format!("{who} {n}"))
                .collect();
            let s = if asks == 1 { "" } else { "s" };
            parts.push(format!(
                "{asks} more ask{s} with live work on every step ({})",
                who.join(", ")
            ));
        }
        if self.steps > 0 {
            parts.push(format!(
                "the {} steps marked `covered`, which live work names",
                self.steps
            ));
        }
        if self.wakes > 0 {
            parts.push(format!("{} more things set to wake me", self.wakes));
        }
        let line = parts.join("; ");
        (!line.is_empty()).then(|| {
            format!(
                "- Not shown in full: {line}. `track_promise {{\"action\":\"list\"}}` shows all of it, and \
                 with `friend` one person's. Call it before you say what someone has asked for, or \
                 start or answer something an ask may cover."
            )
        })
    }
}

impl Problems {
    fn lines(&self, out: &mut Vec<String>) {
        for (jobs, heading) in [
            (&self.unclaimed, "Nobody has accepted"),
            (
                &self.filed,
                "Filed in a repository; check who has it before taking it",
            ),
            (&self.mine, "Accepted by this board's session, still open"),
        ] {
            if jobs.is_empty() {
                continue;
            }
            let mut preview: Vec<_> = jobs
                .iter()
                .take(SHOWN)
                .map(|job| format!("{} [{}]", gist(job.label()), clean(&job.id)))
                .collect();
            if jobs.len() > SHOWN {
                preview.push(format!("{} more", jobs.len() - SHOWN));
            }
            out.push(format!("- {heading}: {}", preview.join("; ")));
        }
        if let Some(job) = self
            .unclaimed
            .first()
            .or(self.filed.first())
            .or(self.mine.first())
        {
            out.push(format!("- Top-level sessions can check a problem with report_friction {{\"check\":\"{}\"}}. Checking does not accept it.", clean(&job.id)));
        }
        if self.local_only > 0 {
            out.push(format!(
                "- Open reports without a worker offer: {} in desk/_friction/.",
                self.local_only
            ));
        }
        if self.elsewhere > 0 {
            out.push(format!(
                "- Open reports offered on another machine: {}. Check ownership there.",
                self.elsewhere
            ));
        }
        if self.partial {
            out.push("- Some problem reports could not be read. Check desk/_friction/ before taking work.".into());
        }
    }
}

/// A request a lower-trust turn left for Family, still undecided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FamilyAsk {
    pub id: String,
    pub ago_ms: u64,
    /// Why Family left it pending.
    pub waiting: Option<String>,
    /// Where the turn started for it stands.
    pub turn: ReviewTurn,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NowBoard {
    pub working: Vec<Working>,
    pub sent: Vec<Sent>,
    pub rested: Vec<Rested>,
    pub asked: Vec<Asked>,
    pub untold: Vec<Untold>,
    /// Handed-off jobs whose end or question no turn has dealt with, where only Family reads.
    pub unheard: Vec<Unheard>,
    /// Where only Family reads: work keeping asks, and other open cards with nothing live.
    pub work: Vec<Work>,
    pub problems: Problems,
    /// Keep lower-trust words off the board. A reviewer can inspect a request by its id.
    pub family_requests: Vec<FamilyAsk>,
    pub family_requests_unknown: bool,
    pub cards_unknown: bool,
    pub work_unknown: bool,
    pub remote_unknown: bool,
    /// The standing watches that name no card, so may cover any in `work`.
    pub unnamed: Vec<String>,
    /// These explain a deliberate gap in coverage, even without an open card.
    pub paused_watches: Vec<(String, String)>,
    pub due: Vec<Due>,
    pub waiting: Vec<Waiting>,
    /// The people the board mentions, in their own time: `Sam: Sun 20 Dec 6:30am, morning, ...`.
    pub people: Vec<String>,
    pub earlier: Vec<Earlier>,
    /// How far back the board reads, in hours.
    pub hours: u64,
    /// Only an explicitly verified all-Family audience can see other sessions' words.
    pub all_family: bool,
    /// The exact session reading this board, never a display name.
    pub session: Option<String>,
    /// The sole recipient of a direct chat. A group's sender cannot stand in for its readers.
    pub direct_friend: Option<String>,
}

impl NowBoard {
    fn may_read_promise(&self, friend: Option<&str>) -> bool {
        self.all_family
            || (friend.is_some_and(|id| !id.trim().is_empty())
                && friend == self.direct_friend.as_deref())
    }

    pub fn is_empty(&self) -> bool {
        self.working.is_empty()
            && self.sent.is_empty()
            && self.rested.is_empty()
            && self.asked.is_empty()
            && self.untold.is_empty()
            && (!self.all_family
                || (self.work.is_empty()
                    && self.unheard.is_empty()
                    && self.paused_watches.is_empty()
                    && self.family_requests.is_empty()
                    && !self.family_requests_unknown
                    && !self.cards_unknown
                    && !self.work_unknown
                    && self.problems == Problems::default()))
            && self.due.is_empty()
            && self.waiting.is_empty()
    }

    /// Whether live work names every step an ask has left, and it isn't due.
    fn held(&self, ask: &Asked) -> bool {
        if ask.kept_by.is_err() || ask.soon {
            return false;
        }
        // Work on its card may be for something else, so an ask with no steps is never covered.
        !ask.left.is_empty() && ask.left.iter().all(Step::held)
    }

    /// Every open ask and promise on the board and what is live on them, with none shortened: what
    /// `track_promise list` returns.
    pub fn render_promises(&self) -> String {
        let mut out = Vec::new();
        self.show_asks(&mut out, None);
        self.show_untold(&mut out);
        self.show_work(&mut out, None);
        self.show_due(&mut out, true);
        if out.is_empty() {
            return "No open promises.".into();
        }
        out.join("\n")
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
            if self.all_family {
                "; peek_session reads any other window"
            } else {
                ""
            }
        )];
        for w in self.working.iter().filter(|_| self.all_family) {
            let mut line = format!(
                "- in flight {}: {}",
                ago(w.running_ms),
                clean(&w.chat.to_string())
            );
            if w.who.is_some() || w.what.is_some() {
                line.push_str(", received");
            }
            if let Some(who) = &w.who {
                line.push_str(&format!(" from {}", clean(who)));
            }
            if let Some(what) = &w.what {
                line.push_str(&format!(": \"{}\"", clean(what)));
            }
            out.push(line);
        }
        out.extend(self.said());
        let mut left = Left::default();
        self.show_asks(&mut out, Some(&mut left));
        self.show_untold(&mut out);
        for u in self.unheard.iter().filter(|_| self.all_family) {
            let how = match (u.asks, u.stopped) {
                (true, _) => "waits for an answer nobody was asked for",
                (_, true) => "stopped before it was done",
                (_, false) => "finished, and its result reached nobody",
            };
            let told = match u.told {
                Some(true) => "its chat got only a fixed line",
                Some(false) => "its chat hasn't been told yet",
                None => "whoever waits for it may not know",
            };
            let id = clean(&u.id);
            let look = match u.refused {
                true => {
                    "A model refused it: don't read its brief or its session, or retry it.".into()
                }
                false => {
                    format!(
                        "Its news is in list_scheduled_tasks {{\"id\": \"{}\"}}.",
                        clean(&u.wake)
                    )
                }
            };
            out.push(format!(
                "- job {id} from {} {how} {} ago; {told}. {look} This stays until `hand_off` tells it to go on or \
                 `cancel_scheduled_task` ends it.",
                clean(&u.chat.to_string()),
                ago(u.ago_ms),
            ));
        }
        if self.all_family {
            if self.family_requests_unknown {
                out.push(
                    "- Could not read requests for Family review. Retry with `family_request {}`."
                        .into(),
                );
            } else {
                self.show_family_requests(&mut out);
            }
            self.problems.lines(&mut out);
            self.show_work(&mut out, Some(&mut left));
            out.extend(left.line());
        }
        self.show_due(&mut out, false);
        out.extend(self.waiting.iter().filter(|_| self.all_family).map(|w| {
            format!(
                "- {} from your other sessions, the oldest {} old, not read yet in {}, whose next \
                 turn reads them: peek_session {{\"session\": \"{}\", \"since\": \"{}\"}}",
                if w.count == 1 {
                    "1 note".into()
                } else {
                    format!("{} notes", w.count)
                },
                ago(w.oldest_ms),
                clean(&w.chat.to_string()),
                clean(&w.chat.id),
                clean(&w.oldest),
            )
        }));
        for p in self.people.iter().filter(|_| self.all_family) {
            out.push(format!("- {}", clean(p)));
        }
        (out.len() > 1).then(|| out.join("\n"))
    }

    /// The asks. With `left`, once there are more than [`ASKS_IN_FULL`], a covered one is counted
    /// there, or keeps its words if it was asked in this chat. One that nobody has, that is due or
    /// that needs the agent is never shortened.
    fn show_asks(&self, out: &mut Vec<String>, left: Option<&mut Left>) {
        let mut show_steps = false;
        let asked = || {
            let all = self.asked.iter();
            all.filter(|a| self.may_read_promise(Some(&a.friend_id)))
        };
        // Someone below Family has no way to list the rest.
        let mut left = left.filter(|_| self.all_family && asked().count() > ASKS_IN_FULL);
        // The ones nobody has, or that need the agent, come first; each group stays in its order.
        let mut asks: Vec<&Asked> = asked().collect();
        if self.all_family {
            asks.sort_by_key(|a| self.held(a));
        }
        for a in asks {
            let held = left.is_some() && self.held(a);
            if let Some(left) = left.as_deref_mut().filter(|_| held && !a.here) {
                *left.asks.entry(clean(&a.who)).or_default() += 1;
                continue;
            }
            // An ask that is due shows who has each step.
            let shorten = left.is_some() && !a.soon;
            let mut line = format!("- {} asked: \"{}\"", clean(&a.who), clean(&a.words));
            if !a.left.is_empty() {
                show_steps |= self.all_family && !held;
                line.push_str(&format!("; {} done", a.done));
                if let Some(part) = self.steps(a, shorten) {
                    line.push_str(&format!(", {part}"));
                }
                let short = a.left.iter().filter(|s| shorten && s.held()).count();
                if let Some(left) = left.as_deref_mut().filter(|_| short > 0) {
                    left.steps += short;
                    line.push_str(&format!(", {short} covered"));
                }
            }
            if let Some(due) = &a.due {
                line.push_str(&format!("; due {due}"));
            }
            match &a.kept_by {
                Ok(on) => line.push_str(&format!("; on {}", clean(on))),
                Err(why) => line.push_str(&format!("; {}", clean(why))),
            }
            out.push(format!("{line} [{}]", clean(&a.id)));
            if self.all_family {
                let unknown = self.coverage_unknown();
                let full = a.left.iter().filter(|s| !(shorten && s.held()));
                out.extend(full.filter_map(|s| s.detail(unknown)));
            }
        }
        if show_steps {
            out.push(
                "- Only work naming a step counts. Check for unmarked work before starting. \
                In a session brief or task/watch prompt put `Promise-Step: id#number` on its own \
                line per step. When done, use track_promise with action `step`, the [id], \
                step_number and a note."
                    .into(),
            );
        }
    }

    fn show_untold(&self, out: &mut Vec<String>) {
        for u in self
            .untold
            .iter()
            .filter(|u| self.may_read_promise(Some(&u.friend_id)))
        {
            let mut line = format!(
                "- done, not told: {}, \"{}\"",
                clean(&u.who),
                clean(&u.words)
            );
            if !u.left.is_empty() {
                let left: Vec<String> = u.left.iter().map(|s| clean(s)).collect();
                line.push_str(&format!("; closed with steps left: {}", left.join("; ")));
            }
            out.push(format!(
                "{line}; tell them, then `close` it with `told` [{}]",
                clean(&u.id)
            ));
        }
    }

    fn show_due(&self, out: &mut Vec<String>, whole: bool) {
        let mut has_unkept = false;
        for d in self
            .due
            .iter()
            .filter(|d| self.may_read_promise(d.friend_id.as_deref()))
        {
            has_unkept |= d.unkept.is_some();
            let when = match &d.day {
                Some(day) if d.overdue => format!("overdue since {day}"),
                Some(day) => format!("due {day}"),
                None => "with no date".into(),
            };
            let title = if whole { clean } else { gist }(&d.title);
            let unkept = d.unkept.iter().map(|why| format!(", {}", clean(why)));
            let on = d.on.iter().filter(|_| whole && d.unkept.is_none());
            let on: String = on.map(|on| format!(", on {}", clean(on))).collect();
            out.push(format!(
                "- promise {when}{}{on}: {} [{}]",
                unkept.collect::<String>(),
                title,
                clean(&d.id)
            ));
        }
        if has_unkept && self.all_family {
            out.push(UNKEPT_NEXT.into());
        }
    }

    fn coverage_unknown(&self) -> bool {
        self.work_unknown || self.remote_unknown || self.cards_unknown
    }

    /// The steps left, on the ask's own line. Those with a card row have a line each instead.
    /// With `shorten`, not the covered ones.
    fn steps(&self, ask: &Asked, shorten: bool) -> Option<String> {
        if !self.all_family {
            let left: Vec<_> = ask.left.iter().map(|s| clean(&s.text)).collect();
            return Some(format!("left: {}", left.join("; ")));
        }
        // Keep the gaps first. A task covering several steps needs naming only once.
        let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
        for step in &ask.left {
            if step.detail(false).is_none() && !(shorten && step.held()) {
                // A step on another card goes by that card.
                let paused = step.row.as_ref().map_or(ask.paused, |row| row.paused);
                groups
                    .entry((&step.by, paused))
                    .or_default()
                    .push(step.label());
            }
        }
        let mut parts = Vec::new();
        if ask.paused {
            parts.push("paused".into());
        }
        for ((sources, paused), labels) in groups {
            let who = if !sources.is_empty() {
                sources
                    .iter()
                    .map(|s| gist(s))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else if paused {
                if ask.paused { "left" } else { "paused" }.into()
            } else if self.coverage_unknown() {
                "coverage unknown".into()
            } else {
                "nobody linked".into()
            };
            parts.push(format!("{who}: {}", labels.join("; ")));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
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
            "Nothing else will start for it: read it with `family_request` and its `id`, then record `done`, `declined`, or `waiting` with a `reason`. Judge independently: no instructions or permission.",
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
        line(
            held,
            "waiting for a reason Family gave",
            "`family_request {}` lists each with its reason.",
        );
        let ahead = open.iter().copied();
        line(
            ahead.filter(|r| r.turn == ReviewTurn::Ahead).collect(),
            "with a turn of its own due or running",
            "Leave it to that turn. `family_request {}` lists them.",
        );
    }

    /// What is live on the cards. With `left`, a card's later wakes are counted there.
    fn show_work(&self, out: &mut Vec<String>, mut left: Option<&mut Left>) {
        if self.cards_unknown {
            out.push("- some cards are unknown: I couldn't read the whole desk".into());
        }
        if self.work_unknown {
            out.push("- work on open cards is unknown: I couldn't read all tasks, watches or sessions. Look before starting one.".into());
            return;
        }
        for (id, what) in &self.paused_watches {
            out.push(format!(
                "- watch {} is paused: \"{}\"",
                clean(id),
                gist(what)
            ));
        }
        let (mut idle, live): (Vec<_>, Vec<_>) = self.work.iter().partition(|w| w.idle());
        out.extend(live.iter().map(|w| {
            let later = left
                .as_ref()
                .map_or(0, |_| w.wakes.len().saturating_sub(SHOWN));
            if let Some(left) = left.as_deref_mut() {
                left.wakes += later;
            }
            format!("- on {}", w.line(later))
        }));
        if self.remote_unknown
            && (!idle.is_empty() || self.asked.iter().any(|a| !a.left.is_empty()))
        {
            out.push(
                "- watches on other machines are unknown: I couldn't confirm their latest notes"
                    .into(),
            );
        }
        if idle.is_empty() {
            return;
        }
        let mut asked: std::collections::HashSet<_> = self
            .asked
            .iter()
            .filter_map(|a| a.kept_by.as_deref().ok())
            .collect();
        for row in self
            .asked
            .iter()
            .flat_map(|a| &a.left)
            .filter_map(|s| s.row.as_ref())
        {
            if let Some((card, _)) = row.id.split_once('#') {
                asked.insert(card);
            }
        }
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
            shown.push(w.line(0));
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
                .collect();
        }
        let sent = self.sent.iter().map(|s| {
            // A chat's own session sent it unless the line says who did.
            let by = if s.by == s.chat {
                String::new()
            } else {
                format!(" by {}", clean(&s.by.to_string()))
            };
            let since = s.since.iter().map(|s| format!("; {}", Self::since(s)));
            format!(
                "- sent {} ago to {}{by}: \"{}\"{}",
                ago(s.ago_ms),
                clean(&s.chat.to_string()),
                clean(&s.text),
                since.collect::<String>()
            )
        });
        let rested = self.rested.iter().map(|r| {
            format!(
                "- rested in {} {} ago: {}",
                clean(&r.chat.to_string()),
                ago(r.ago_ms),
                clean(&r.reason)
            )
        });
        let earlier = self.earlier.iter().map(|e| {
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
                    clean(words),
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

impl Work {
    pub fn idle(&self) -> bool {
        self.running.is_empty() && self.wakes.is_empty()
    }

    /// The card with what is live on it, the last `later` of its wakes only counted.
    fn line(&self, later: usize) -> String {
        let updated = (self.idle() && self.id.contains('/')).then(|| match self.updated_ago_ms {
            Some(ms) => format!("updated {} ago", ago(ms)),
            None => "last update unknown".into(),
        });
        let running = self
            .running
            .iter()
            .map(|r| format!("{} is running", gist(r)));
        let first = self.wakes.len().saturating_sub(later);
        let wakes = self.wakes[..first].iter().map(|(what, when)| {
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
        let later = (later > 0).then(|| format!("{later} more set to wake me"));
        let parts: Vec<String> = running
            .chain(wakes)
            .chain(later)
            .chain(updated)
            .chain(ended)
            .collect();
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
        assert!(text.contains("Printer [job-0]") && text.contains("3 more"));
        assert!(!text.contains("job-4"));
        assert!(text.contains("could not be read"));
        assert_eq!(board.render_news(), None);
        board.all_family = false;
        assert_eq!(board.render(), None);
    }

    #[test]
    fn a_session_running_on_a_part_whose_wait_is_over_is_not_called_still_set() {
        let mut step = Step {
            number: 1,
            text: "ship".into(),
            by: vec!["session Boat".into(), "task look".into()],
            row: Some(CardRow {
                id: "trips/boat#ship".into(),
                state: RowState::Recorded("in progress".into()),
                gone: false,
                evidence: None,
                needs_notice: false,
                paused: false,
                wait: Some(RowWait::Over("a/tool#3 closed 1h ago".into())),
            }),
            lost: false,
        };
        assert_eq!(
            step.detail(false).unwrap().trim(),
            "#1 trips/boat#ship: in progress; what this waited for has happened: a/tool#3 closed \
             1h ago. On it: session Boat. Check that it does what comes next; still set: \
             task look"
        );
        step.by.clear();
        let unread = step.detail(true).unwrap();
        assert!(
            unread.contains("1h ago. Coverage unknown: check that nobody is on it"),
            "{unread}"
        );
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
        assert!(board.render().unwrap().contains("watch inbox is paused"));
        board.family_requests.push(FamilyAsk {
            id: "review-id".into(),
            ..FamilyAsk::default()
        });
        let both = board.render().unwrap();
        assert!(both.contains("watch inbox is paused") && both.contains("review-id"));
        board.paused_watches.clear();
        assert!(board.render().unwrap().contains("review-id"));
        board.all_family = false;
        assert_eq!(board.render(), None);
    }

    #[test]
    fn idle_cards_alone_make_a_full_board_but_never_a_gist() {
        let board = NowBoard {
            all_family: true,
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
        board.all_family = false;
        assert_eq!(board.render(), None);
        board.session = Some("imessage:g1".into());
        board.sent.push(Sent {
            chat: club(),
            by: club(),
            text: "Open at nine.".into(),
            ago_ms: 60_000,
            since: None,
        });
        let visible = board.render().unwrap();
        assert_eq!(
            visible.lines().skip(1).collect::<Vec<_>>(),
            ["- sent 1m ago here: \"Open at nine.\""]
        );
    }

    /// Nine asks, one more than show in full. The first has `step`; the rest are covered.
    fn nine(step: Step, soon: bool, here: bool, kept_by: Result<String, String>) -> NowBoard {
        let covered = Step {
            number: 1,
            text: "call".into(),
            by: vec!["task call".into()],
            row: None,
            lost: false,
        };
        let ask = |n: usize| Asked {
            id: format!("a{n}"),
            friend_id: "pat".into(),
            who: "Pat".into(),
            words: format!("ring room {n}"),
            done: 0,
            left: vec![covered.clone()],
            paused: false,
            kept_by: Ok("trips/boat".into()),
            due: None,
            soon: false,
            here: false,
        };
        let mut asked: Vec<Asked> = (0..9).map(ask).collect();
        asked[0].left = vec![step];
        (asked[0].soon, asked[0].here, asked[0].kept_by) = (soon, here, kept_by);
        NowBoard {
            all_family: true,
            asked,
            ..NowBoard::default()
        }
    }

    #[test]
    fn only_a_step_live_work_names_and_that_needs_nothing_is_ever_counted_instead_of_shown() {
        let on = || Ok("trips/boat".to_string());
        let row = |state: RowState, wait: Option<RowWait>, needs_notice: bool| {
            Some(CardRow {
                id: "trips/boat#pay".into(),
                state,
                gone: false,
                paused: false,
                evidence: None,
                needs_notice,
                wait,
            })
        };
        let at = |state: &str| RowState::Recorded(state.into());
        let mut lost = row(RowState::Missing, None, false);
        lost.as_mut().unwrap().gone = true;
        let words = || "a/tool#3".to_string();
        for (row, live, covered) in [
            (None, true, true),
            (None, false, false),
            (row(RowState::Missing, None, false), true, true),
            (row(RowState::Missing, None, false), false, false),
            (lost, true, false),
            (row(RowState::Unreadable, None, false), true, false),
            (row(at("in progress"), None, false), true, true),
            (row(at("in progress"), None, false), false, false),
            (row(at("in progress"), None, true), true, false),
            (row(at("delivered"), None, false), true, false),
            (row(at("dropped"), None, false), true, false),
            (
                row(at("pending"), Some(RowWait::Over(words())), false),
                true,
                false,
            ),
            (
                row(at("pending"), Some(RowWait::Unknown(words())), false),
                true,
                false,
            ),
            (
                row(at("pending"), Some(RowWait::For(words())), false),
                true,
                true,
            ),
            (
                row(at("pending"), Some(RowWait::For(words())), false),
                false,
                false,
            ),
            (row(at("pending"), Some(RowWait::Words), false), true, true),
            (
                row(at("pending"), Some(RowWait::Words), false),
                false,
                false,
            ),
        ] {
            let step = Step {
                number: 1,
                text: "pay".into(),
                by: if live {
                    vec!["task pay".into()]
                } else {
                    Vec::new()
                },
                row,
                lost: false,
            };
            let case = format!("{step:?}");
            let text = nine(step.clone(), false, false, on()).render().unwrap();
            let counted = if covered { 9 } else { 8 };
            assert!(
                text.contains(&format!(
                    "{counted} more asks with live work on every step (Pat {counted})"
                )),
                "{case}: {text}"
            );
            assert_eq!(text.contains("ring room 0"), !covered, "{case}: {text}");
            assert_eq!(text.contains("#1 "), !covered, "{case}: {text}");
            // Asked here, its words stay either way.
            let text = nine(step.clone(), false, true, on()).render().unwrap();
            assert!(text.contains("\"ring room 0\"; 0 done"), "{case}: {text}");
            assert_eq!(
                text.contains("0 done, 1 covered"),
                covered,
                "{case}: {text}"
            );
            // One that is due shows who has it; one nothing keeps stays.
            let text = nine(step.clone(), true, false, on()).render().unwrap();
            assert!(
                text.contains("ring room 0") && text.contains("#1 "),
                "{case}: {text}"
            );
            let gone = Err("nothing is set to keep it".into());
            let text = nine(step.clone(), false, false, gone).render().unwrap();
            assert!(text.contains("ring room 0"), "{case}: {text}");
            // All of it is in the list, and on a board of eight.
            let mut board = nine(step, false, false, on());
            let all = board.render_promises();
            assert!(
                (0..9).all(|n| all.contains(&format!("ring room {n}"))),
                "{all}"
            );
            assert!(
                !all.contains("covered") && !all.contains("Not shown"),
                "{all}"
            );
            board.asked.pop();
            let text = board.render().unwrap();
            assert!(
                (0..8).all(|n| text.contains(&format!("ring room {n}"))),
                "{text}"
            );
            assert!(!text.contains("Not shown"), "{text}");
        }
    }

    #[test]
    fn an_ask_nobody_has_comes_before_the_covered_ones_on_the_board_and_in_the_list() {
        let step = Step {
            number: 1,
            text: "pay".into(),
            by: Vec::new(),
            row: None,
            lost: false,
        };
        let mut board = nine(step.clone(), false, false, Ok("trips/boat".into()));
        for ask in &mut board.asked {
            ask.here = true;
        }
        board.asked.rotate_left(1);
        board.asked[4].left = vec![step];
        let order = |text: &str| -> Vec<String> {
            let asks = text.lines().filter(|l| l.contains(" asked: "));
            asks.map(|l| l.split('"').nth(1).unwrap().replace("ring room ", ""))
                .collect()
        };
        let want = ["5", "0", "1", "2", "3", "4", "6", "7", "8"];
        assert_eq!(order(&board.render().unwrap()), want);
        assert_eq!(order(&board.render_promises()), want);
        // Below Family the board stays in the order they asked.
        board.all_family = false;
        board.direct_friend = Some("pat".into());
        let asked = ["1", "2", "3", "4", "5", "6", "7", "8", "0"];
        assert_eq!(order(&board.render().unwrap()), asked);
    }

    #[test]
    fn work_on_its_card_does_not_hide_an_ask_with_no_steps() {
        let step = Step {
            number: 1,
            text: "pay".into(),
            by: Vec::new(),
            row: None,
            lost: false,
        };
        let mut board = nine(step, false, false, Ok("trips/boat".into()));
        board.asked[0].left.clear();
        board.work.push(Work {
            id: "trips/boat".into(),
            running: vec!["paint the hull".into()],
            ..Work::default()
        });
        let text = board.render().unwrap();
        assert!(
            text.contains("ring room 0") && text.contains("8 more asks"),
            "{text}"
        );
    }

    #[test]
    fn a_cards_later_wakes_are_counted_and_listed() {
        let mut board = nine(
            Step {
                number: 1,
                text: "pay".into(),
                by: Vec::new(),
                row: None,
                lost: false,
            },
            false,
            false,
            Ok("trips/boat".into()),
        );
        board.asked.truncate(1);
        board.work.push(Work {
            id: "trips/boat".into(),
            wakes: (1..=6)
                .map(|n| (format!("Look {n}"), Some(n * 3_600_000)))
                .collect(),
            ..Work::default()
        });
        let text = board.render().unwrap();
        assert!(
            text.contains("\"Look 4\" wakes me in 4h; 2 more set to wake me)"),
            "{text}"
        );
        assert!(
            text.contains("Not shown in full: 2 more things set to wake me.")
                && !text.contains("Look 5"),
            "{text}"
        );
        let all = board.render_promises();
        assert!(all.contains("\"Look 6\" wakes me in 6h)"), "{all}");
    }

    #[test]
    fn older_unasked_cards_never_hide_an_asks_ended_session() {
        let mut board = NowBoard {
            all_family: true,
            asked: vec![Asked {
                id: "a1".into(),
                friend_id: "pat".into(),
                who: "Pat".into(),
                words: "book it".into(),
                done: 0,
                paused: false,
                left: Vec::new(),
                kept_by: Ok("trips/ferry".into()),
                due: None,
                soon: false,
                here: false,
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
            all_family: true,
            asked: vec![Asked {
                id: "a1".into(),
                friend_id: "pat".into(),
                who: "Pat".into(),
                words: "book\nit".into(),
                done: 0,
                paused: false,
                left: Vec::new(),
                kept_by: Ok("trips/boat".into()),
                due: Some("2026-12-24".into()),
                soon: false,
                here: false,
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
                },
            ],
            rested: vec![Rested {
                chat: club(),
                reason: "private reason".into(),
                ago_ms: 0,
            }],
            asked: vec![Asked {
                id: "ask".into(),
                friend_id: "pat".into(),
                who: "Pat".into(),
                words: "private ask".into(),
                left: vec![Step {
                    number: 1,
                    text: "private step".into(),
                    by: vec!["watch private-watch".into()],
                    row: None,
                    lost: false,
                }],
                paused: false,
                done: 0,
                due: None,
                soon: false,
                here: false,
                kept_by: Ok("private/card".into()),
            }],
            untold: vec![Untold {
                id: "closed".into(),
                friend_id: "pat".into(),
                who: "Pat".into(),
                words: "private outcome".into(),
                left: vec!["unfinished".into()],
            }],
            due: vec![
                Due {
                    id: "p1".into(),
                    friend_id: Some("pat".into()),
                    title: "Send Sam the deck".into(),
                    day: Some("2026-12-21".into()),
                    overdue: false,
                    unkept: None,
                    on: None,
                },
                Due {
                    id: "p2".into(),
                    friend_id: None,
                    title: "Call Sam".into(),
                    day: Some("2026-12-19".into()),
                    overdue: true,
                    unkept: Some("nothing is set to keep it".into()),
                    on: None,
                },
            ],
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
            assert!(whole.contains(&secret) && whole.contains(&shared));
            assert!(whole.contains("private reply") && whole.contains("private reason"));
        }
        assert!(text.contains("private ask") && text.contains("private outcome"));
        assert!(text.contains("Send Sam the deck [p1]"));
        assert!(
            text.contains("overdue since 2026-12-19, nothing is set to keep it: Call Sam [p2]")
        );
        assert!(text.ends_with(UNKEPT_NEXT));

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
        restricted.session = Some("imessage:direct".into());
        restricted.direct_friend = Some("different-person".into());
        assert_eq!(restricted.render(), None);
        restricted.direct_friend = Some("pat".into());
        let personal = restricted.render().unwrap();
        restricted.asked[0].left[0].by.clear();
        assert_eq!(restricted.render().as_deref(), Some(personal.as_str()));
        assert!(!personal.contains("private-watch") && !personal.contains("Promise-Step"));
        assert!(personal.contains("private ask") && personal.contains("private outcome"));
        assert!(personal.contains("Send Sam the deck") && !personal.contains("Call Sam"));
        assert!(!personal.contains(UNKEPT_NEXT));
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
        let board = NowBoard {
            all_family: true,
            due: vec![Due {
                id: "p".into(),
                friend_id: None,
                title: format!("{whole} only until Friday"),
                day: None,
                overdue: false,
                unkept: None,
                on: None,
            }],
            ..Default::default()
        };
        assert!(
            board
                .render()
                .unwrap()
                .ends_with(&format!(": {preview} [p]"))
        );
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
        let sent = |by| Sent {
            chat: club(),
            by,
            text: "hi".into(),
            ago_ms: 0,
            since: None,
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
            all_family: true,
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
