//! The agent's other copies: the same agent running on more than one machine at once.
//!
//! No copy is in charge, none waits for permission, and nothing records who should do what. A
//! chat only one machine's sense reaches is answered there. What every copy has (a habit, a
//! scheduled task, a message in an account two machines are signed in to) is done at once by the
//! first copy in an order worked out afresh from the habit, task or chat; each later one waits a
//! little longer and then does it, unless it is done by then.
//!
//! A run under way holds the others off only while it gets on: its transcript, a tool's output, a
//! sub-agent's steps or the model's stream grows. One that stands still for [`SILENT`] is not
//! waited for, however well the rest of its daemon does. A tool that may say nothing for longer
//! (a build, a wait) names its own limit once, as it starts, and the silence counts from there.
//! Just before an answer goes out the chat itself is read (`ouro_sense_host`'s `copies`).
//!
//! Each copy tells the others what it did by publishing a small note to a ref of its own on the
//! bundle's git remote, `refs/ouro/copies/<machine>`. Nobody else writes it, and it grants
//! nothing: a copy whose note stops moving is simply not counted on any more. Notes name chats and
//! hold task prompts, so they are encrypted with `state/copies.key`, which never goes to git: it
//! is kept in the agent's vault, where the first copy puts it and each new one gets it. With `sync` off in
//! `agent.json`, or no remote, there are no copies and none of this runs.
//!
//! Doctor lists the copies from their notes ([`report`]) and judges them ([`health`]): the agent
//! is safe from losing a machine only while two copies are alive on two hosts. Whether each of
//! them can answer people is judged apart ([`readiness`]).

use crate::Daemon;
use crate::canonical_session;
use crate::hands::messages;
use crate::heart::asks;
use crate::heart::git::Address;
use crate::heart::git::{address, git_in, run_until, run_with_all_it_starts};
use crate::heart::habit_pause;
use crate::heart::monitors::{self, Watched};
use crate::proprioception::now_board::Lately;
use crate::senses::peers;
use crate::senses::teams_endpoint::{self, Word};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ouro_arc::{
    ArcStore, HEARD_BY_EVERY_COPY, HabitReceipt, KIND_SCHEDULED_TASKS, RecentTurn, ScheduledTask,
    answers, format_iso8601_utc,
};
use ouro_core::exec::{Clock, OutputOnceEnded, Progress};
use ouro_core::telemetry::{EchoSink, Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::{Copies as OtherCopies, Host, Refusal, Say, Unfinished};
use ouro_sense_sdk::HealthStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

mod sends;

mod calls;
pub use calls::{Call, For, NoReceipt, SessionMachine, Watch};
pub(crate) use calls::{FOR_ANOTHER, abroad, from_abroad, is_abroad};
pub(crate) mod cancels;
mod cards;
mod channels;
pub use channels::{ChannelClaim, Claimed, claim, give_back};
mod conversation;
pub(crate) use conversation::{CHAT_READ_LIMIT, NotesAhead, session as chat_session};
mod left;
pub(crate) mod loss;
mod objects;
mod remote;
mod texts;
pub(crate) use texts::KIND_SHOWN_ELSEWHERE;
mod takeover;
mod watches;

pub(crate) use calls::{NO_ANSWER, NO_FILES, Unanswered};

const REFS: &str = "refs/ouro/copies/";
/// What was said in a copy's chats has a commit of its own at `<WORDS><machine>`, so a beat that
/// has nothing new to tell of them sends none of it again.
const WORDS: &str = "refs/ouro/words/";
/// How far ahead of this machine's clock a note may be and still be dated: two clocks never agree
/// exactly, and a note can be read moments after it is written.
// 30 s: slugger-mini-ouroboros-holds 2026-12-27, #3910, one beat; guess, not measured
const CLOCK_SLACK: u64 = BEAT;
const MINUTE: u64 = 60_000;
/// How often a copy with company publishes its note and reads the others'.
const BEAT: u64 = 30_000;
/// Two beats: #3380 2026-12-24, how long another copy can trust an absence; the return
/// window is derived from that same rule.
const FRESH_ABSENCE: u64 = 2 * BEAT;
/// How often a copy on its own looks for company.
const LONE_LOOK: u64 = MINUTE;
/// How often a copy on its own publishes, so a new one finds it.
const LONE_NOTE: u64 = 15 * MINUTE;
/// How long each copy after the first waits before it acts: longer than a beat, so the word of
/// a copy that is on it arrives first.
const TURN_TO_ACT: u64 = 45_000;
/// A copy whose note has not moved for this long is not counted on.
pub const SILENT: u64 = 3 * MINUTE;
/// A copy not heard for this long is no company.
const GONE: u64 = 60 * MINUTE;
/// How long a copy that starts next to others, or for the first time, reads before it acts: long
/// enough for a lone copy to notice it and say what it is on.
const SETTLE: u64 = 90_000;
/// A copy not heard for this long no longer makes the others careful when they start.
const FORGOTTEN: u64 = 7 * 24 * 60 * MINUTE;
/// How long an address to commit under is kept while the bundle's git config stays as it is. It may
/// come from the commits on the remote, and those can change.
// 1 h: Claude 01-01, #6418, so a busy machine asks git once an hour and not for every note; a guess.
const ADDRESS_AGAIN: u64 = 60 * MINUTE;
/// How long work stays in a note.
const NOTE_WINDOW: u64 = 24 * 60 * MINUTE;
const NOTE_TURNS: u32 = 300;
/// How many refusals a note tells of, however old: a refused message stays owed until it's answered.
// 100: Claude 01-01, #6429, a guess: months of refusals, in some 20 kB of a note.
// unseen: another machine learned the older ones when they were new, unless it was away since.
const NOTE_REFUSALS: u32 = 100;
/// The cut-off runs this copy gave up ([`Copies::give_up_old_runs`]).
const KIND_GIVEN_UP: &str = "given_up_runs";
/// How long one git command here may take, and one to the remote that somebody waits for: the last
/// note of a daemon that stops, the first read of one that starts, and a note sent for a tool. A
/// beat's read that takes longer counts as one that can't reach the remote until it has.
const GIT_LIMIT: Duration = Duration::from_secs(20);
/// How long a beat's note may take to reach the remote, and its read to come back. Nobody waits for
/// them, and the next ones go a beat later whether or not these are back. So what the others hear is
/// notes a beat apart, however long each was on the way.
// As long as SILENT: Claude 01-01, #6357; derived: a copy whose notes take longer counts as gone before
// the first slow one arrives. A beat apart, 6 are on the way at once, and with messages waiting
// (GIT_LIMIT apart) at most 9.
const REMOTE_LIMIT: Duration = Duration::from_millis(SILENT);
/// Of how many notes the commits are kept, to know a newer one on the remote from an older one.
// 64: Claude 01-01, #6357, a guess: many more than can be on the way at once. An older one is looked at
// before it is replaced, which takes another trip.
const WRITTEN: u64 = 64;
/// How long a beat's read waits for its note to go out first. With that done, it also hears what
/// the others said to the note.
// 5 s: Claude 01-01, #6357, a guess: longer than a push takes on a machine that isn't busy, and short
// beside the minutes a slow one may take.
const HEAD_START: Duration = Duration::from_secs(5);
/// How much longer than one command everything may take that a note needs which somebody waits for.
// 3 times: Claude 01-01, #6357. It is what such a note could take when it had to wait for a beat's note and
// its read to be over first, 20 s each.
const WAITED_FOR: u32 = 3;
/// How long the vault may take, first sign-in included. Shorter than [`SILENT`], since a copy
/// without a key sends no note meanwhile.
const VAULT_LIMIT: Duration = Duration::from_secs(120);
/// How often the vault is asked again while the copies don't have the same key.
const VAULT_AGAIN: u64 = 15 * MINUTE;
/// Notes written, also those that never got out, between tidy-ups of the notes' own repository.
const TIDY_EVERY: u64 = 1_000;
/// The same after one that had to leave what was new.
// 50: Claude 01-01, #6357, a guess: 25 minutes of notes that are a beat apart, so most of them are old
// enough by then.
const TIDY_AGAIN: u64 = 50;
/// The first note written since the start to be followed by a tidy-up, about five minutes in when others
/// are around. After the first notes a waiting message needs the repository
/// ([`State::told_and_read`]).
const TIDY_FIRST: u64 = 10;

/// What a copy says of itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Note {
    machine: String,
    name: String,
    /// The machine it runs on ([`host_id`]). Empty when it can't tell, or from a build before
    /// notes said.
    #[serde(default)]
    host: String,
    at_ms: u64,
    /// When it last started a turn.
    #[serde(default)]
    acted_ms: Option<u64>,
    /// It stopped on purpose, so nobody needs to wait for it.
    #[serde(default)]
    stopped: bool,
    /// Separate from `senses`: a paused sense is still connected, including for routing.
    /// A build that doesn't say is not evidence of a working second copy.
    #[serde(default)]
    paused: Option<bool>,
    #[serde(default)]
    people_senses: Option<Vec<String>>,
    #[serde(default)]
    senses: Vec<String>,
    /// How long each sense every copy hears ([`HEARD_BY_EVERY_COPY`]) has not been connected
    /// there, in ms. Missing from a build before notes said.
    #[serde(default)]
    without: HashMap<String, u64>,
    #[serde(default)]
    turns: Vec<RecentTurn>,
    /// Messages only this machine was given and whose turns are open, for a copy that has to
    /// finish them ([`left`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unfinished: Vec<Unfinished>,
    /// Messages of other machines it took over in the last [`FORGOTTEN`] and finished, by key. A
    /// machine back after days still has them open, when `turns` no longer says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    finished: Vec<String>,
    /// Currently held habit sessions, independently of the bounded turn journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    running_habits: Option<Vec<String>>,
    /// The encrypted blob with what was said in its chats ([`WORDS`]). Older copies have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation: Option<String>,
    #[serde(skip)]
    words: Option<Arc<conversation::Snapshot>>,
    /// It stopped with a card changed that `conversation` doesn't tell of.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cards_untold: bool,
    #[serde(default)]
    receipts: Vec<HabitReceipt>,
    /// When this copy last warned about each peer doctor line in the note window.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    peer_warnings: BTreeMap<String, u64>,
    #[serde(default)]
    tasks: Vec<ScheduledTask>,
    /// Where those came from, as it is kept there: a source this build can't read must not cost
    /// the whole note. A task that isn't here has none there, or its build doesn't say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    task_sources: BTreeMap<String, Value>,
    /// A busy chat owns this occurrence, even when the sender has stopped making
    /// progress. For forwarded lines, ask the holding copy about its exact send.
    #[serde(default)]
    handed: HashMap<String, Vec<ouro_arc::ForwardedReminder>>,
    /// The receiver can speak for this occurrence before its caller has said a word.
    #[serde(default)]
    holding: HashMap<String, String>,
    #[serde(default)]
    relay_answers: HashMap<String, ouro_arc::ReminderRelay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    relay_submissions: Vec<String>,
    /// Chats where it asked for an approval that is still open.
    #[serde(default)]
    asking: Vec<String>,
    /// The repositories of the desks that Desk's work starter serves there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    serves: Vec<String>,
    /// The cards something there is on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    on_cards: Vec<String>,
    /// `turns` has every turn that came in since then.
    #[serde(default)]
    turns_since_ms: u64,
    #[serde(default)]
    given_up: Vec<GivenUp>,
    /// What it says about Teams ([`teams_endpoint`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    teams: Option<Word>,
    /// Its build sends for another machine ([`calls`]).
    #[serde(default)]
    takes_calls: bool,
    /// Those with files too.
    #[serde(default)]
    takes_files: bool,
    /// It can phone someone now, and its build does so for another machine.
    #[serde(default)]
    takes_phone_calls: bool,
    /// Its build reads and steers a session for another machine.
    #[serde(default)]
    takes_session_calls: bool,
    /// Its build takes a text to the agent that another machine has first ([`texts`]).
    #[serde(default)]
    takes_texts: bool,
    /// The tools that read what only some machines have ([`Here::answers`]). Missing from a build
    /// that can't be asked.
    #[serde(default)]
    answers: Option<Vec<String>>,
    /// The watches it keeps that aren't over. A build that doesn't say takes no call to end one.
    #[serde(default)]
    watches: Option<Vec<String>>,
    /// What those are for.
    #[serde(default)]
    watching: Vec<Watched>,
    #[serde(default)]
    command_watches: Vec<watches::CommandWatch>,
    #[serde(default)]
    takes_command_watches: bool,
    /// Latest explicit declaration for each machine, including ones that have returned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    losses: BTreeMap<String, u64>,
    /// Watches cancelled there while the machines that keep them couldn't be heard ([`cancels`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cancels: Vec<String>,
    /// The newest messages a model refused a turn on there ([`NOTE_REFUSALS`]), without their words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refusals: Vec<ouro_arc::Refusal>,
    /// Its build reads the others' `cancels`.
    #[serde(default)]
    takes_cancels: bool,
    /// Where people reach the agent's iMessage account, when its sense is connected there.
    #[serde(default)]
    addresses: Vec<String>,
    /// When the texts its person sent the agent showed up there ([`texts`]).
    #[serde(default)]
    shown: Vec<texts::ShownText>,
    /// Its sends to people outside the chat it answered, each before it went out and then as
    /// it went ([`sends`]). None is an old build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sends: Option<Vec<sends::Sent>>,
    /// The sign-ins that end soon that the agent was told of there.
    #[serde(default)]
    ends_told: Vec<EndTold>,
    /// When each thing the agent can do last worked there ([`Had::key`]), however long ago.
    /// Missing from a build before notes said.
    #[serde(default)]
    worked: Option<BTreeMap<String, u64>>,
    /// The machine that had this one's id before it, when its home folder was copied here.
    #[serde(default)]
    before: Option<Before>,
    /// An earlier build's note, which didn't say, may have had tool servers `worked` lacks.
    #[serde(default)]
    older: bool,
    /// So may one written with a key that has been replaced, with anything else.
    #[serde(default)]
    lost: bool,
    /// Its turns under way and what it said lately, for the other machines' now boards.
    #[serde(default)]
    lately: Lately,
}

/// A sign-in's end the agent was told of ([`peers::Ending`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct EndTold {
    key: String,
    ends_ms: u64,
    told_ms: u64,
}

/// What a machine last said worked there.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Before {
    name: String,
    at_ms: u64,
    /// By [`Had::key`].
    worked: BTreeMap<String, u64>,
    /// Its build didn't say which tool servers worked.
    older: bool,
    /// What it said before its key was replaced can't be known.
    #[serde(default)]
    lost: bool,
}

impl From<&Note> for Before {
    fn from(note: &Note) -> Self {
        let then = || {
            let here = Here {
                senses: note.senses.clone(),
                answers: note.answers.clone().unwrap_or_default(),
                ..Here::default()
            };
            let working = here.working().into_iter();
            working.map(|key| (key, note.at_ms)).collect()
        };
        Self {
            name: note.name.clone(),
            at_ms: note.at_ms,
            worked: note.worked.clone().unwrap_or_else(then),
            older: note.worked.is_none() || note.older,
            lost: note.lost,
        }
    }
}

/// The machine whose note `own` is, when that was another one with this one's id.
fn before(own: &Note, host: &str) -> Option<Before> {
    let moved = !own.host.is_empty() && !host.is_empty() && own.host != host;
    if !moved {
        return own.before.clone();
    }
    let mut before = Before::from(own);
    before.name += " (the machine this one was copied from)";
    Some(before)
}

/// One thing the agent could do on another machine ([`had_elsewhere`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Had {
    pub kind: Kind,
    pub name: String,
    /// The machine's name.
    pub on: String,
    /// How long ago that machine last had it working.
    pub ago_ms: u64,
    /// That machine is up, and it still worked there when its last note was written.
    pub alive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sense,
    /// A tool server from `mcpServers`, a plugin or Desk.
    Server,
    /// A tool that reads what only some machines have ([`Here::answers`]).
    Reader,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Sense, Self::Server, Self::Reader];

    fn prefix(self) -> &'static str {
        match self {
            Self::Sense => "sense:",
            Self::Server => "server:",
            Self::Reader => "reader:",
        }
    }
}

impl Had {
    fn key(kind: Kind, name: &str) -> String {
        format!("{}{name}", kind.prefix())
    }
}

/// What the agent's other machines last had working, and what of it can't be known.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Elsewhere {
    /// Each thing once, from the machine that had it last.
    pub had: Vec<Had>,
    /// The names of the machines whose notes were read.
    pub machines: Vec<String>,
    /// Other machines' notes that can't be read with the key here.
    pub unreadable: usize,
    /// Those of `machines` whose build didn't say which tool servers worked.
    pub older: Vec<String>,
    /// Those that lost their own record when the key for the notes was replaced.
    pub lost: Vec<String>,
    /// This machine did, or the one whose home folder it is a copy of.
    pub lost_here: bool,
    /// Why no machine leaves notes ([`report`]).
    pub off: Option<String>,
    /// Why the notes couldn't be read, so that nothing is known of any other machine.
    pub unread: Option<String>,
}

impl Elsewhere {
    pub fn find(&self, kind: Kind, name: &str) -> Option<&Had> {
        let mut had = self.had.iter();
        had.find(|h| h.kind == kind && h.name == name)
    }
}

/// A run a restart cut off that won't be gone on with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct GivenUp {
    /// `habit:<id>` or `scheduled:<id>`.
    what: String,
    due_ms: u64,
    at_ms: u64,
}

/// What this machine's senses are doing now.
#[derive(Default)]
pub struct Here {
    /// The connected senses.
    pub senses: Vec<String>,
    /// Enabled senses for people that aren't paused or reporting a fault.
    pub people_senses: Vec<String>,
    /// Whether it can phone someone.
    pub phones: bool,
    /// The tools whose source it has: `whereabouts` its Find My, `read_chat` its person's Messages,
    /// `contact_cards` its person's contacts, `list_scheduled_tasks` always its own tasks.
    pub answers: Vec<String>,
    /// The session of each chat turn under way and how far it is, by its key.
    pub sessions: HashMap<String, (String, Progress)>,
    /// How far each other turn is, by its session.
    pub others: HashMap<String, Progress>,
    pub running_habits: Vec<String>,
    /// Chats with an approval open.
    pub asking: Vec<String>,
    /// The repositories of the desks that Desk's work starter serves here.
    pub serves: Vec<String>,
    /// The cards something here is on.
    pub on_cards: Vec<String>,
    /// What this copy says about Teams.
    pub teams: Option<Word>,
    /// Where people reach the agent's iMessage account, from its connected sense.
    pub addresses: Vec<String>,
    /// The home of the person whose Messages can be read here.
    pub messages_home: Option<PathBuf>,
    /// Each tool server set up here and whether it is connected, which isn't known of one that
    /// nothing has started yet. `None` when none of it can be told.
    pub servers: Option<Vec<(String, Option<bool>)>>,
    /// What the now board says of this machine's sessions.
    pub lately: Lately,
}

/// Another copy as this one last heard it, for the now board.
pub(crate) struct There {
    pub machine: String,
    pub name: String,
    pub heard_ms: u64,
    pub stopped: bool,
    pub alive: bool,
    pub lately: Lately,
}

impl Here {
    pub fn of(daemon: &Daemon, host: Option<&Host>) -> Self {
        let mut answers = vec![
            For::ListScheduledTasks.tool().into(),
            For::TuneHabit.tool().into(),
            For::SentMessageStatus.tool().into(),
        ];
        if host.is_some_and(crate::hands::tools::finds_people) {
            answers.push(For::Whereabouts.tool().into());
        }
        let home = daemon.messages_home.as_ref();
        let messages_home = home.filter(|home| messages::is_set_up(home)).cloned();
        if home.is_some_and(|home| messages::can_ask_here(home)) {
            answers.push(For::ReadChat.tool().into());
            answers.push(For::ContactCards.tool().into());
        }
        let mut people_senses = daemon.bundle().agent.enabled_senses();
        people_senses.retain(|id| {
            crate::nerves::sense_checks::reaches_people(id)
                && host.is_some_and(|h| {
                    h.is_connected(id)
                        && !daemon.is_sense_paused(id)
                        && !h.health(id).is_some_and(|r| {
                            matches!(r.status, HealthStatus::NeedsConfig | HealthStatus::Error)
                        })
                })
        });
        Self {
            senses: Vec::new(),
            people_senses: people_senses.into_iter().map(str::to_owned).collect(),
            phones: host.is_some_and(crate::hands::tools::phones),
            answers,
            sessions: host.map(Host::running_sessions).unwrap_or_default(),
            others: daemon.steering.progress(),
            running_habits: daemon.running_habits(),
            asking: host.map(Host::chats_asking).unwrap_or_default(),
            serves: daemon.desks_served_here(),
            on_cards: lock(&daemon.on_cards).clone(),
            teams: None,
            addresses: host
                .filter(|h| h.is_connected("imessage"))
                .and_then(|h| h.health("imessage"))
                .map(|h| h.addresses)
                .unwrap_or_default(),
            messages_home,
            servers: Some(daemon.mcp_tools().connected()),
            lately: Lately::of(daemon),
        }
    }

    /// The [`Had::key`] of each thing that works here now.
    fn working(&self) -> Vec<String> {
        let senses = self.senses.iter().map(|s| Had::key(Kind::Sense, s));
        let servers = self
            .servers
            .iter()
            .flatten()
            .filter(|(_, up)| *up == Some(true));
        // Every machine lists its own tasks.
        let everywhere = For::ListScheduledTasks.tool();
        let readers = self.answers.iter().filter(|t| *t != everywhere);
        senses
            .chain(servers.map(|(s, _)| Had::key(Kind::Server, s)))
            .chain(readers.map(|t| Had::key(Kind::Reader, t)))
            .collect()
    }
}

/// Where a copy stands in doing something once for all of them ([`Copies::turn`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// No other copy was heard this week, or the bundle isn't synced.
    Alone,
    /// No live copy stands before this one.
    First,
    /// A live copy does it first. That one may be unable to, so wait for it once, not for ever.
    Later,
    /// It hasn't yet read who else is up.
    Unsure,
}

/// [`Copies::turn`] of the agent in `bundle`. A synced bundle whose copies can't be followed may
/// have others all the same, so this one doesn't count as alone.
pub fn turn_of(copies: Option<&Copies>, bundle: &Path, what: &str) -> Turn {
    match (copies, Place::find(bundle)) {
        (Some(copies), _) => copies.turn(what),
        (None, Err(SYNC_OFF | NO_REMOTE)) => Turn::Alone,
        (None, _) => Turn::First,
    }
}

/// Another copy as this one last heard it.
pub struct Other {
    pub machine: String,
    pub name: String,
    /// How long ago its note last moved, by this machine's clock.
    pub quiet_ms: u64,
    /// Its last note says it stopped on purpose.
    pub stopped: bool,
    pub teams: Option<Word>,
}

/// How far a run on another copy is, as this machine sees it.
#[derive(Clone, Copy)]
struct Trail {
    at: u64,
    /// When this machine last saw it grow.
    grew_ms: u64,
    call: u64,
    /// When the silent tool call it is in ends at the latest. Set once, when that call is first
    /// seen, so nothing its copy says later can put it off.
    until_ms: u64,
}

struct Peer {
    note: Note,
    /// When this machine last saw its note change, by this machine's own clock.
    moved_ms: u64,
    /// Each run under way there.
    trails: HashMap<String, Trail>,
    /// When its note last listed each sense.
    senses: HashMap<String, u64>,
    /// When this machine first heard of it.
    met_ms: u64,
    /// When this machine first read a note of it. That note may have been on its way for long.
    found_ms: u64,
}

impl Peer {
    fn new(note: Note, moved_ms: u64, before: Option<&Self>) -> Self {
        let running = note.turns.iter().filter(|t| t.state == "running");
        let trails = running.map(|t| {
            let known = before.and_then(|b| b.trails.get(&t.key));
            let stands = known.filter(|k| k.at == t.trail);
            let same_call = known.filter(|k| k.call == t.call);
            let limit = if t.call == 0 { 0 } else { t.limit_ms };
            let trail = Trail {
                at: t.trail,
                grew_ms: stands.map_or(moved_ms, |k| k.grew_ms),
                call: t.call,
                until_ms: same_call.map_or(moved_ms.saturating_add(limit), |k| k.until_ms),
            };
            (t.key.clone(), trail)
        });
        let mut senses = before.map(|b| b.senses.clone()).unwrap_or_default();
        senses.extend(note.senses.iter().map(|s| (s.clone(), moved_ms)));
        Self {
            trails: trails.collect(),
            senses,
            met_ms: before.map_or(moved_ms, |b| b.met_ms),
            found_ms: before.map_or(moved_ms, |b| b.found_ms),
            note,
            moved_ms,
        }
    }

    fn alive(&self, now: u64) -> bool {
        !self.note.stopped && now.saturating_sub(self.moved_ms) < SILENT
    }

    /// Why it can't be asked now.
    fn quiet(&self, now: u64) -> Option<String> {
        let ago = now.saturating_sub(self.moved_ms) / MINUTE;
        (!self.alive(now)).then(|| format!("it was last heard {ago} minutes ago"))
    }

    /// Whether `sense` is connected there. A note without it may only mean that it restarts, so
    /// it counts as gone once the notes have been without it for [`SILENT`].
    fn has_sense(&self, sense: &str) -> bool {
        let listed = self.senses.get(sense).copied().unwrap_or(self.met_ms);
        self.moved_ms.saturating_sub(listed) < SILENT
    }

    /// Whether it wrote just now that it has long been without `sense`. A copy that connects it
    /// again says so at once. An older note, or one from a clock that runs ahead, proves nothing.
    fn hears_nothing(&self, sense: &str, now: u64) -> bool {
        let without = self.note.without.get(sense);
        without.is_some_and(|ms| *ms >= SILENT)
            && self.note.at_ms <= now
            && now - self.note.at_ms < FRESH_ABSENCE
    }

    /// How long the run it has under way in `chat` has stood still, if it has one.
    fn still(&self, chat: &str, now: u64) -> Option<u64> {
        let turns = self.note.turns.iter();
        turns
            .filter(|t| same_chat(&t.chat) == same_chat(chat))
            .filter_map(|t| self.trails.get(&t.key))
            .map(|t| now.saturating_sub(t.grew_ms.max(t.until_ms)))
            .min()
    }
}

impl State {
    /// The claims at `stage`, each as it was made: one given up and made again is another.
    fn claims_at(&self, stage: Stage) -> Vec<(String, u64)> {
        let claims = self.claims.iter().filter(|(_, c)| c.stage == stage);
        claims.map(|(key, c)| (key.clone(), c.id)).collect()
    }

    fn move_claims(&mut self, claims: Vec<(String, u64)>, to: Stage) {
        for (key, id) in claims {
            if let Some(claim) = self.claims.get_mut(&key).filter(|c| c.id == id) {
                claim.stage = to;
            }
        }
    }

    /// Whether the other copies have been told of `key` and heard since. Asks for it if not.
    fn claim(&mut self, key: &str, chat: &str, now: u64) -> bool {
        // The others count a claim that nothing comes of for only so long.
        self.claims
            .retain(|_, c| now.saturating_sub(c.began_ms) < SILENT);
        let ids = &mut self.claims_made;
        let claim = self.claims.entry(key.into()).or_insert_with(|| {
            *ids += 1;
            Claim {
                id: *ids,
                chat: chat.into(),
                began_ms: now,
                stage: Stage::Untold,
            }
        });
        // A copy that can read the notes but not write its own acts late rather than never.
        let mute = now.saturating_sub(claim.began_ms) >= SETTLE && self.read_ms >= claim.began_ms;
        claim.stage == Stage::Heard || mute
    }

    /// Whether this copy claimed other work in `chat` that it is still on.
    fn has_claimed(&self, chat: &str) -> bool {
        self.acting
            .iter()
            .any(|(key, (at, _))| self.claimed.contains(key) && same_chat(at) == same_chat(chat))
    }

    fn alone(&self, now: u64) -> bool {
        // A machine that slept, or can't read the others, doesn't know.
        now >= self.settle_until
            && now.saturating_sub(self.read_ms) < SILENT
            && !self.heard_within(now, GONE)
    }

    /// Whether `what` holds for a turn in another copy's note that answers the message `key` does.
    fn any_says(&self, key: &str, what: impl Fn(&Note, &RecentTurn) -> bool) -> bool {
        self.peers.values().any(|p| {
            let mut turns = p.note.turns.iter();
            turns.any(|t| answers(&t.key) == answers(key) && what(&p.note, t))
        })
    }

    /// Whether the turn `t` in another copy's note is done. One whose answer never left isn't once
    /// another computer has its channel: the copy that wrote it can't send it any more.
    fn is_done(&self, note: &Note, t: &RecentTurn) -> bool {
        let sense = t.chat.split(':').next().unwrap_or_default();
        t.state == "done"
            && !(t.went_out == Some(false) && self.channels.is_elsewhere(sense, &note.machine))
    }

    /// Why this copy may know less than the other machines' notes say.
    fn cant_tell(&self, now: u64) -> Option<&'static str> {
        if now.saturating_sub(self.read_ms) >= SILENT {
            return Some(NOTES_OUT_OF_REACH);
        }
        (!self.unread.is_empty()).then_some(COPY_UNREADABLE)
    }

    /// Whether this copy has lately read every machine's note, so [`Self::cant_hear`] says nothing
    /// of any.
    fn hears_all(&self, now: u64) -> bool {
        self.unread.is_empty() && now.saturating_sub(self.read_ms) < SILENT
    }

    /// Why this copy can't tell whether the machine `home` is up, when it can't: not hearing it
    /// says something about this machine, not about that one.
    fn cant_hear(&self, home: &str, now: u64) -> Option<&'static str> {
        if now.saturating_sub(self.read_ms) >= SILENT {
            return Some(NOTES_OUT_OF_REACH);
        }
        let mut notes = self.peers.values().map(|p| &p.note);
        let known = notes.find(|n| is_home(home, &n.machine, &n.name));
        // A note that can't be read tells its machine's id but not its name.
        let mut unread = self.unread.iter();
        unread
            .any(|(machine, _)| known.is_none_or(|n| n.machine == *machine))
            .then_some(COPY_UNREADABLE)
    }

    fn heard_within(&self, now: u64, window: u64) -> bool {
        let mut peers = self.peers.values();
        peers.any(|p| now.saturating_sub(p.moved_ms) < window)
    }

    /// Whether another copy may be on something this one can't know of yet. Not for ever: one
    /// that can't reach the remote acts after about 3 minutes (90 s when it has just started) on
    /// the notes it last had. They may miss what another copy did since, so work can be late or
    /// done twice, but never lost.
    fn unsure(&self, now: u64) -> bool {
        now < self.settle_until
            || self.misses_word(now)
                && self
                    .blind_since
                    .is_none_or(|since| now.saturating_sub(since) < SETTLE)
    }

    /// Whether no other copy can be on a message of `sense`: there are others, and each says it
    /// doesn't hear it. A copy that starts needn't settle for that message first, once it has
    /// [`Self::told_and_read`] too.
    fn alone_hears(&self, sense: &str, now: u64) -> bool {
        let mut peers = self.peers.values();
        self.unread.is_empty()
            && self.heard_within(now, FORGOTTEN)
            && peers
                .all(|p| p.hears_nothing(sense, now) || now.saturating_sub(p.moved_ms) >= FORGOTTEN)
    }

    /// Whether the notes were read after this copy's own said it has `sense`, and after `heard_ms`.
    /// Of two copies that connect it at once, the one that speaks last then reads of the other.
    fn told_and_read(&self, sense: &str, heard_ms: u64) -> bool {
        let told = self.told_ms.get(sense);
        told.is_some_and(|told| self.read_ms >= heard_ms.max(*told))
    }

    /// Takes in that `read`, a beat's made with `connected`, hasn't reached the remote.
    fn lose_remote(&mut self, read: &remote::Reading, connected: &[String], now: u64) {
        if self.heard_read > read.number() {
            return;
        }
        self.blind_since.get_or_insert(now);
        self.slow_since.get_or_insert(now);
        // A remote out of reach mustn't strand a listener that is back.
        if now.saturating_sub(self.read_ms) >= SILENT {
            for sense in connected {
                self.absences.remove(sense);
            }
        }
    }

    /// Whether there are others, and what they did lately isn't known here.
    fn misses_word(&self, now: u64) -> bool {
        self.heard_within(now, FORGOTTEN) && now.saturating_sub(self.read_ms) >= SILENT
    }
}

/// Who reads the notes.
#[derive(Clone, Copy)]
enum Reader<'a> {
    /// A beat, while these senses are connected here.
    Beat(&'a [String]),
    /// A chat turn, which has someone waiting.
    Chat,
}

enum Absence {
    /// Until when a peer can rely on the note, including a push still in flight.
    Pending(u64),
    /// What other listeners had queued at the first read after that boundary.
    Checked { at: u64, queued: HashSet<String> },
}

/// Work asked for. Of two copies that both say so before they listen, at least one hears the other.
struct Claim {
    id: u64,
    chat: String,
    began_ms: u64,
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Untold,
    /// A note that has it reached the remote.
    Told,
    /// The others' notes were read after that.
    Heard,
}

/// An address to commit under, from when the bundle's git config was the one with this hash.
struct KeptAddress {
    config: [u8; 32],
    at_ms: u64,
    email: String,
}

/// What a note needs git for, looked up before its turn at the repository: there, others would wait
/// for it too.
struct Looked {
    /// The address to commit under.
    email: String,
    /// The changed cards, and git's id for each.
    cards: (Vec<cards::Seen>, Option<Vec<String>>),
}

/// Whom a note is written for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NoteFor {
    /// A round of the beat. It needs none of its own if one begun after it asked is written.
    Round,
    /// Someone who waits for it to be out.
    Caller,
    /// A daemon that stops.
    Goodbye,
}

/// Why [`Copies::turn_of`] is asked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asks {
    First,
    /// It waited, or was tried before, so another copy may be on it.
    Again,
    /// It has had its place in line, and starts now if no other copy is on it.
    Now,
}

#[derive(Default)]
struct State {
    peers: BTreeMap<String, Peer>,
    /// When the other notes were last read.
    read_ms: u64,
    /// When this copy's own note last reached the remote.
    noted_ms: u64,
    /// How many rounds asked for a note, and how many of them had when the last one was begun that is
    /// written. It says what each of those had to say.
    rounds_asked: u64,
    rounds_noted: u64,
    /// How many notes were written, and the number of the last one that went out.
    notes_written: u64,
    note_out: u64,
    /// The commit of this machine's note that the remote last had, as far as known; empty for none.
    on_remote: String,
    /// The commits of the last notes written, by number.
    written: BTreeMap<u64, String>,
    /// The last read whose refs were kept, and the last one that was taken in.
    kept_read: u64,
    heard_read: u64,
    /// The notes' repository is to be tidied up.
    tidy_due: bool,
    /// The last tidy-up left what was new, since something was on the way.
    tidied_partly: bool,
    /// A round is asking the vault for the key.
    asks_vault: bool,
    /// For [`left`].
    back: left::Back,
    /// When the last note that went out got to the remote, as far as known here. It can be minutes
    /// after it was written, and the others count from then at the soonest.
    out_ms: u64,
    /// When the last note was written that had gone out as the last read began. So the others, had
    /// they said anything of it by then, have been heard.
    heard_noted: u64,
    /// When each thing last worked here, for [`Note::worked`].
    worked: BTreeMap<String, u64>,
    /// What the last note that went out said worked here.
    told_worked: HashSet<String>,
    /// The changed cards that the last note told of.
    told_cards: Vec<cards::Seen>,
    /// For [`Note::before`].
    before: Option<Before>,
    /// What this machine's last note said worked has been taken over from it.
    recalled: bool,
    /// For [`Note::older`].
    older: bool,
    /// For [`Note::lost`].
    lost: bool,
    settle_until: u64,
    /// Since when each sense every copy hears has not been connected here.
    without_since: HashMap<String, u64>,
    /// Since when this copy's note on the remote says it has each sense.
    told_ms: HashMap<String, u64>,
    /// What the last note said about Teams.
    told_teams: Option<teams_endpoint::Word>,
    absences: HashMap<String, Absence>,
    /// When the vault was last asked for the key, and whether it gave it.
    vault: Option<(u64, bool)>,
    /// The other machines whose note can't be read with the key here.
    unread: Unread,
    /// Since when the notes can't be read.
    blind_since: Option<u64>,
    /// Since when each read failed or was slow. What came is then old already.
    slow_since: Option<u64>,
    /// It has been logged that this copy acts all the same.
    acts_blind: bool,
    /// Work this copy is on, with its chat and when it began.
    acting: HashMap<String, (String, u64)>,
    /// Shared work this copy asks for: the others are told it is on it, and it begins once it
    /// has heard them after that.
    claims: HashMap<String, Claim>,
    claims_made: u64,
    /// The keys in `acting` that were claimed first.
    claimed: HashSet<String>,
    takeovers: HashMap<String, takeover::Active>,
    /// Since when each piece of shared work waits its turn, when it was last asked about here, and
    /// when it was first.
    asked: HashMap<String, (u64, u64, u64)>,
    /// Reuse the ciphertext while the words and the vault key are unchanged, and when it was made, in
    /// seconds.
    sealed_conversation: Option<(String, u64)>,
    /// The commit that last had it.
    words_commit: String,
    /// Git's ids for the changed cards, so that it is asked for each only once.
    card_versions: HashMap<cards::Seen, String>,
    /// This machine's own note as a read found it before this copy wrote one, and whether it couldn't
    /// be read.
    own_found: Option<(Option<Note>, bool)>,
    address: Option<KeptAddress>,
    /// The texts timed here lately.
    shown: Vec<texts::ShownText>,
    /// The sends this copy announced lately, by key ([`sends`]).
    sending: HashMap<String, sends::Sent>,
    channels: channels::Channels,
}

/// Where the notes go.
#[derive(Clone)]
pub struct Place {
    pub bundle: PathBuf,
    pub remote: String,
    pub machine: String,
    pub name: String,
    /// The machine it runs on, as [`host_id`] tells it; empty when that can't be told.
    pub host: String,
    /// With a vault, where the notes' key comes from.
    pub vault: Option<AskVault>,
}

/// The vault's key for the notes, given the one this machine has, which the vault takes when it
/// has none. It stops waiting for the vault once the last argument says so.
pub type AskVault =
    Arc<dyn Fn(Option<&str>, &dyn Fn() -> bool) -> Result<Zeroizing<String>, String> + Send + Sync>;

/// `sync` is off in `agent.json` (or it can't be read), so this is the agent's only copy.
pub const SYNC_OFF: &str = "sync_off";
/// `sync` is on, but the bundle's git has no remote by the name it gives.
pub const NO_REMOTE: &str = "no_remote";
/// This machine has no id, and can't be given one in `~/.ouro-cli/machine.json`.
pub const NO_MACHINE_ID: &str = "no_machine_id";

impl Place {
    /// This machine's place among the copies of the agent in `bundle`, when its bundle is synced.
    pub fn of(bundle: &Path) -> Option<Self> {
        Self::find(bundle).ok()
    }

    /// [`Self::of`], or why there is none: [`SYNC_OFF`], [`NO_REMOTE`] or [`NO_MACHINE_ID`].
    pub fn find(bundle: &Path) -> Result<Self, &'static str> {
        let agent = std::fs::read_to_string(bundle.join("agent.json"));
        let agent: Value = agent
            .ok()
            .and_then(|a| serde_json::from_str(&a).ok())
            .unwrap_or_default();
        if agent["sync"]["enabled"] != true {
            return Err(SYNC_OFF);
        }
        let remote = agent["sync"]["remote"].as_str().unwrap_or("origin");
        let config = std::fs::read_to_string(bundle.join(".git/config")).unwrap_or_default();
        if !remote.contains(['/', ':']) && !config.contains(&format!("[remote \"{remote}\"]")) {
            return Err(NO_REMOTE);
        }
        let machine = ouro_core::turn::local_machine_id().map_err(|_| NO_MACHINE_ID)?;
        let vault = ouro_vault::AgentVault::of(bundle).map(|vault| -> AskVault {
            Arc::new(move |here, stop| {
                let here = here.map(|key| Zeroizing::new(key.to_owned()));
                let ask = move |v: &ouro_vault::AgentVault| {
                    v.copies_key(here.as_ref().map(|key| key.as_str()))
                };
                Ok(vault.until(stop, ask)?)
            })
        });
        Ok(Self {
            bundle: bundle.to_path_buf(),
            remote: remote.into(),
            name: ouro_core::turn::read_local_machine_name()
                .unwrap_or_else(|| ouro_core::turn::local_host_id().into()),
            host: host_id().into(),
            machine,
            vault,
        })
    }

    /// The notes' own repository: the bundle's would fill with old notes.
    fn repo(&self) -> PathBuf {
        self.bundle.join("state/copies.git")
    }

    /// Git in `repo`, a bare one. The bundle's own settings say how to reach and sign in to its
    /// remote.
    fn git_in_bundles_terms(&self, repo: &Path) -> std::process::Command {
        let mut c = git_in(repo);
        let config = self.bundle.join(".git/config");
        c.arg("-c")
            .arg(format!("include.path={}", config.display()));
        c.args(["-c", "core.bare=true", "--git-dir=."]);
        c
    }

    /// The address to commit under, or why git couldn't say.
    fn address(&self, limit: Duration, stop: &AtomicBool) -> Result<Address, String> {
        let bundle = &self.bundle;
        let agent = bundle.file_stem().unwrap_or_default().to_string_lossy();
        // A bundle can reach its remote by address and be in no repository. Git has nothing to say
        // of one then, and ends as it does for a fault.
        let missing = |dir: &Path| {
            let found = dir.join(".git").symlink_metadata();
            found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        if std::fs::canonicalize(bundle).is_ok_and(|real| real.ancestors().all(missing)) {
            let email = crate::heart::git::made_up_address(&agent);
            return Ok(Address {
                email,
                made_up: true,
            });
        }
        let in_bundle = |args: &[&str]| {
            let mut c = git_in(bundle);
            c.args(args);
            run_until(c, None, limit, stop)
        };
        address(in_bundle, &agent, || {
            Ok(format!("--remotes={}", self.remote))
        })
    }

    /// Makes the notes' repository.
    fn open(&self) -> Result<(), String> {
        self.open_with(GIT_LIMIT, &AtomicBool::new(false))
    }

    fn open_with(&self, limit: Duration, stop: &AtomicBool) -> Result<(), String> {
        // The key must never reach git.
        ouro_arc::assert_state_ignored(&self.bundle).map_err(|e| e.to_string())?;
        let repo = self.repo();
        if repo.join("HEAD").exists() {
            return Ok(());
        }
        let init = |dir: &Path| {
            let mut c = self.git_in_bundles_terms(dir);
            c.args(["init", "-q", "--bare"]);
            run_with_all_it_starts(c, None, limit, stop, &|_| {}).map(drop)
        };
        if repo.exists() {
            return init(&repo);
        }
        // Another process must see either no repository or a complete one.
        let making = repo.with_extension("git.new");
        if making.exists() {
            std::fs::remove_dir_all(&making).map_err(|e| e.to_string())?;
        }
        std::fs::create_dir_all(&making).map_err(|e| e.to_string())?;
        init(&making)?;
        std::fs::rename(&making, &repo).map_err(|e| e.to_string())
    }
}

pub struct Copies {
    started_ms: u64,
    place: Place,
    store: ArcStore,
    clock: Arc<dyn Clock>,
    /// When this daemon began to hear the others.
    began_ms: u64,
    here: Box<dyn Fn() -> Here + Send + Sync>,
    log: Arc<dyn TelemetrySink>,
    state: Mutex<State>,
    /// Held while git works in the notes' own repository, and never while it is on its way to the
    /// remote or back.
    git: Mutex<()>,
    /// How many reads and notes are on the way.
    under_way: AtomicUsize,
    /// Takes the remote's place for the notes, in tests only.
    handed: Option<HandedNotes>,
    /// The host of this machine's chats ([`left`]).
    host: std::sync::OnceLock<left::ChatHost>,
    /// How long one git command may take. Its own, so a test can hold one for longer.
    git_limit: Duration,
    /// How long a beat's note or read may be on the way: [`REMOTE_LIMIT`], but in tests.
    remote_limit: Duration,
    /// How many chat turns wait for `git`. A beat lets them go first: someone waits for them.
    chats_waiting: AtomicUsize,
    /// A chat has something to tell that no note has yet.
    chat_news: AtomicBool,
    stop: AtomicBool,
    watch_ready: AtomicBool,
    kicked: (Mutex<bool>, Condvar),
    calls: calls::Calls,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One machine may write a chat `iMessage;-;+1555…` where another writes `any;-;+1555…`.
pub(crate) fn same_chat(chat: &str) -> &str {
    chat.rsplit(';').next().unwrap_or(chat)
}

/// Whether sessions `a` and `b` are one chat: its sub-agents count as it.
pub(crate) fn same_session(a: &str, b: &str) -> bool {
    let chat = |s: &str| {
        let s = s.split("/sub-").next().unwrap_or(s);
        let sense = s.split(':').next().unwrap_or_default().to_string();
        (sense, same_chat(s).to_string())
    };
    chat(a) == chat(b)
}

/// Where `machine` stands in the fixed order of copies for `chat`: lowest first.
pub(crate) fn place_in_line(machine: &str, chat: &str) -> [u8; 32] {
    Sha256::digest(format!("{}\n{machine}", same_chat(chat))).into()
}

/// The key of the run of task `id` due at `at_ms`.
pub fn task_run(id: &str, at_ms: u64) -> String {
    format!("scheduled:{id}:{at_ms}")
}

/// What tells this machine apart from every other, whoever runs on it and whatever it is called:
/// the id its operating system keeps for it (macOS's `IOPlatformUUID`, Linux's
/// `/etc/machine-id`, Windows' `MachineGuid`), hashed so the notes don't carry it. A hostname
/// won't do: a network can rename a Mac, and two containers on one host have names of their own.
/// Empty where no such id can be read, as in a container without the host's `/etc/machine-id`;
/// such a copy is never counted as a machine of its own.
pub fn host_id() -> &'static str {
    static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        let id = os_machine_id().map(|id| id.trim().to_string());
        let id = id.filter(|id| !id.is_empty());
        id.map_or_else(String::new, |id| {
            let hash = Sha256::digest(format!("ouro-host\n{id}"));
            hash[..8].iter().map(|b| format!("{b:02x}")).collect()
        })
    })
}

#[cfg(target_os = "macos")]
fn os_machine_id() -> Option<String> {
    use ouro_core::exec::OutputOnceEnded;
    let out = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output_once_ended()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // `    "IOPlatformUUID" = "0A1B…"`
    let line = text.lines().find(|l| l.contains("\"IOPlatformUUID\""))?;
    line.rsplit('"').nth(1).map(str::to_string)
}

#[cfg(target_os = "linux")]
fn os_machine_id() -> Option<String> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .iter()
        .find_map(|path| {
            std::fs::read_to_string(path)
                .ok()
                .filter(|id| !id.trim().is_empty())
        })
}

#[cfg(windows)]
fn os_machine_id() -> Option<String> {
    let out = std::process::Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Cryptography",
            "/v",
            "MachineGuid",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    // `    MachineGuid    REG_SZ    0a1b…`
    let line = text.lines().find(|l| l.contains("MachineGuid"))?;
    line.split_whitespace().nth(2).map(str::to_string)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn os_machine_id() -> Option<String> {
    None
}

/// Whether a task that could still run is switched off on its copy. That is that copy's alone:
/// the others neither hear of it nor switch it on again.
fn paused_here(t: &ScheduledTask) -> bool {
    t.status == "active" && !t.enabled
}

/// Whether `home`, as a habit or task names the machine it belongs to, is the one with this id
/// and name. A Mac's name may come with `.local` or without.
fn is_home(home: &str, id: &str, name: &str) -> bool {
    let bare = |name: &str| name.to_lowercase().trim_end_matches(".local").to_string();
    home == id || bare(home) == bare(name)
}

/// Which of two copies' accounts of one task is the later. At the same run, one that ended knows
/// more than one still to run, and that one more than one cut off (`interrupted`).
fn how_far(t: &ScheduledTask) -> (bool, Option<u64>, u8, Option<u64>) {
    let stage = match t.status.as_str() {
        "interrupted" => 0,
        _ if t.enabled || paused_here(t) => 1,
        _ => 2,
    };
    (t.status == "cancelled", t.last_run_ms, stage, t.next_run_ms)
}

/// The key the copies share.
fn key(bundle: &Path) -> Option<XChaCha20Poly1305> {
    let text = std::fs::read_to_string(bundle.join("state/copies.key")).ok()?;
    XChaCha20Poly1305::new_from_slice(&BASE64.decode(text.trim()).ok()?).ok()
}

/// Makes the key, unless this machine has one.
fn make_key(bundle: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let path = bundle.join("state/copies.key");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        file => file?,
    };
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    writeln!(file, "{}", BASE64.encode(bytes))
}

/// Puts the vault's key in place of the one here.
fn take_key(bundle: &Path, vault: &AskVault, stop: &dyn Fn() -> bool) -> Result<(), String> {
    use std::io::Write;
    let path = bundle.join("state/copies.key");
    let here = std::fs::read_to_string(&path).ok().map(Zeroizing::new);
    let here = here.as_ref().map(|key| key.trim());
    let key = vault(here, stop)?;
    if here == Some(key.as_str()) {
        return Ok(());
    }
    // A named temporary file is readable by its owner alone.
    let write = || {
        let mut file = tempfile::NamedTempFile::new_in(bundle.join("state"))?;
        writeln!(file, "{}", *key)?;
        file.persist(&path).map_err(|e| e.error)
    };
    write().map(drop).map_err(|e| e.to_string())
}

fn seal(note: &impl Serialize, key: &XChaCha20Poly1305) -> Option<String> {
    seal_bytes(&serde_json::to_vec(note).ok()?, key)
}

fn seal_bytes(bytes: &[u8], key: &XChaCha20Poly1305) -> Option<String> {
    let mut sealed = vec![0; 24];
    getrandom::fill(&mut sealed).ok()?;
    let bytes = key.encrypt(XNonce::from_slice(&sealed), bytes);
    sealed.extend(bytes.ok()?);
    Some(BASE64.encode(sealed))
}

fn unseal<T: serde::de::DeserializeOwned>(line: &str, key: &XChaCha20Poly1305) -> Option<T> {
    serde_json::from_slice(&unseal_bytes(line, key)?).ok()
}

fn unseal_bytes(line: &str, key: &XChaCha20Poly1305) -> Option<Vec<u8>> {
    let sealed = BASE64.decode(line).ok()?;
    let (nonce, bytes) = sealed.split_at_checked(24)?;
    key.decrypt(XNonce::from_slice(nonce), bytes).ok()
}

/// Machines whose note can't be read, with when each wrote it.
type Unread = Vec<(String, u64)>;

/// Notes that copies in one process hand each other without the remote: each machine's, with when it
/// was written, encrypted as on the remote. The words a note names are here too, under [`WORDS`] and
/// their id. For tests of what copies do with the notes they hear: with git, starting its processes
/// takes most of their time.
pub type HandedNotes = Arc<Mutex<BTreeMap<String, (u64, String)>>>;

/// Every copy's note as last fetched, and the machines whose note can't be read, with when it
/// was written.
fn read_notes(place: &Place) -> Option<(Vec<Note>, Unread)> {
    list_notes(place).ok()
}

/// [`read_notes`], or why they can't be read.
fn list_notes(place: &Place) -> Result<(Vec<Note>, Unread), String> {
    let mut c = git_in(&place.repo());
    c.args(["--git-dir=.", "for-each-ref"]);
    c.arg("--format=%(refname) %(committerdate:unix) %(contents:subject)");
    c.arg(REFS);
    let said = run_until(c, None, GIT_LIMIT, &AtomicBool::new(false))?;
    unseal_notes(place, &said)
}

/// [`list_notes`] for what may run where no daemon ever did: a machine that never kept the notes
/// has none, and that is no failure to read them.
fn kept_notes(place: &Place) -> Result<(Vec<Note>, Unread), String> {
    match place.repo().try_exists() {
        Ok(false) => Ok(Default::default()),
        _ => list_notes(place),
    }
}

/// Whether this process can't start git at all: whoever started it may have a `PATH` without it.
fn no_git() -> bool {
    let ran = std::process::Command::new("git")
        .arg("--version")
        .output_once_ended();
    ran.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The time by the machine's own clock, in seconds since 1970, for a commit.
fn wall_s() -> u64 {
    let since = std::time::SystemTime::UNIX_EPOCH.elapsed();
    since.map_or(0, |since| since.as_secs())
}

/// The notes in `said`, a line each: where it is kept, when it was written, and its text.
/// Otherwise which ref there is no note.
fn unseal_notes(place: &Place, said: &str) -> Result<(Vec<Note>, Unread), String> {
    let key = key(&place.bundle);
    let (mut notes, mut unread) = (Vec::new(), Vec::new());
    for line in said.lines() {
        let mut parts = line.splitn(3, ' ');
        let kept = parts.next().unwrap_or_default();
        let machine = kept.trim_start_matches(REFS);
        let at = parts.next().and_then(|at| at.parse::<u64>().ok());
        let at = at.ok_or_else(|| format!("git lists `{kept}`, which is no note"))?;
        let note: Option<Note> = key.as_ref().and_then(|k| unseal(parts.next()?, k));
        match note.filter(|n| n.machine == machine) {
            Some(note) => notes.push(note),
            None => unread.push((machine.to_string(), at * 1_000)),
        }
    }
    Ok((notes, unread))
}

impl Copies {
    pub fn new(
        place: Place,
        store: ArcStore,
        clock: Arc<dyn Clock>,
        here: Box<dyn Fn() -> Here + Send + Sync>,
        log: Arc<dyn TelemetrySink>,
    ) -> Self {
        let began_ms = clock.now_ms();
        let state = State {
            settle_until: began_ms + SETTLE,
            channels: channels::Channels::at_start(&place, began_ms),
            ..State::default()
        };
        Self {
            started_ms: clock.now_ms(),
            place,
            store,
            clock,
            began_ms,
            here,
            log,
            state: Mutex::new(state),
            git: Mutex::new(()),
            under_way: AtomicUsize::new(0),
            handed: None,
            host: std::sync::OnceLock::new(),
            git_limit: GIT_LIMIT,
            remote_limit: REMOTE_LIMIT,
            chats_waiting: AtomicUsize::new(0),
            chat_news: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            watch_ready: AtomicBool::new(false),
            kicked: (Mutex::new(false), Condvar::new()),
            calls: calls::Calls::default(),
        }
    }

    /// Has it give and hear notes through `handed` in place of the remote. What reads the notes
    /// from disk, such as [`report`], hears of none.
    #[cfg(feature = "handed-notes")]
    #[must_use]
    pub fn with_handed_notes(mut self, handed: HandedNotes) -> Self {
        self.handed = Some(handed);
        self
    }

    fn git(&self, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
        self.git_at(&self.place.repo(), args, stdin, &self.stop)
    }

    fn git_at(
        &self,
        repo: &Path,
        args: &[&str],
        stdin: Option<&str>,
        stop: &AtomicBool,
    ) -> Result<String, String> {
        self.git_for(self.git_limit, repo, args, stdin, stop)
    }

    fn git_for(
        &self,
        limit: Duration,
        repo: &Path,
        args: &[&str],
        stdin: Option<&str>,
        stop: &AtomicBool,
    ) -> Result<String, String> {
        let mut c = self.place.git_in_bundles_terms(repo);
        if args.contains(&"commit-tree") {
            let email = self.address(stop, false)?;
            c.args(["-c", "user.name=ouro", "-c", &format!("user.email={email}")]);
        }
        c.args(args);
        run_with_all_it_starts(c, stdin, limit, stop, &|_| {}).map(|s| s.trim().to_string())
    }

    /// Makes the notes' repository.
    fn open(&self) -> Result<(), String> {
        let _git = lock(&self.git);
        self.place.open_with(self.git_limit, &self.stop)
    }

    /// The address to commit under, or why git couldn't say. One that was found is kept, so that not
    /// every note waits for git to say it again. With `hurry`, however long ago that was.
    fn address(&self, stop: &AtomicBool, hurry: bool) -> Result<String, String> {
        let bundle = &self.place.bundle;
        let now = self.clock.now_ms();
        // Read before git is asked: a change made meanwhile then shows at the next commit.
        let config = std::fs::read(bundle.join(".git/config")).ok();
        let config: Option<[u8; 32]> = config.map(|text| Sha256::digest(text).into());
        if let Some(kept) = &lock(&self.state).address
            && Some(kept.config) == config
            && (hurry || now.saturating_sub(kept.at_ms) < ADDRESS_AGAIN)
        {
            return Ok(kept.email.clone());
        }
        let found = self.place.address(self.git_limit, stop)?;
        // One made up isn't kept: the remote may take a commit with a real one any time.
        let config = config.filter(|_| !found.made_up);
        lock(&self.state).address = config.map(|config| KeptAddress {
            config,
            at_ms: now,
            email: found.email.clone(),
        });
        Ok(found.email)
    }

    /// Has the key the copies share in place: the vault's, or one made here for an agent without
    /// a vault. The vault is asked at each start, and again while the key it gave is not the
    /// one another copy writes with.
    fn have_key(&self) -> Result<(), String> {
        let Some(vault) = &self.place.vault else {
            return make_key(&self.place.bundle).map_err(|e| e.to_string());
        };
        let now = self.clock.now_ms();
        let ask = {
            let mut state = lock(&self.state);
            let ask = state.vault.is_none_or(|(asked, gave)| {
                let mut unread = state.unread.iter();
                let unread = unread.any(|(_, at)| now.saturating_sub(*at) < GONE);
                (!gave || unread) && now.saturating_sub(asked) >= VAULT_AGAIN
            });
            let ask = ask && !state.asks_vault;
            if ask && state.noted_ms == 0 {
                // Until it knows what the others are on, it starts nothing.
                state.settle_until = now + VAULT_LIMIT.as_millis() as u64 + SETTLE;
            }
            state.asks_vault |= ask;
            ask
        };
        if ask {
            let end = Instant::now() + VAULT_LIMIT;
            let stop = || self.stop.load(Ordering::SeqCst) || Instant::now() >= end;
            let gave = take_key(&self.place.bundle, vault, &stop).is_ok();
            let now = self.clock.now_ms();
            let mut state = lock(&self.state);
            state.vault = Some((now, gave));
            state.asks_vault = false;
            if state.noted_ms == 0 {
                state.settle_until = now + SETTLE;
            }
        }
        // One it had before serves while the vault is out of reach.
        key(&self.place.bundle)
            .map(|_| ())
            .ok_or_else(|| "no key for the notes".into())
    }

    /// Takes in what works here now, and says when each thing last did.
    fn see_working(&self, here: &Here, now: u64) -> BTreeMap<String, u64> {
        let mut state = lock(&self.state);
        if let Some(servers) = &here.servers {
            // One no longer set up here was taken away, which isn't something a move loses.
            state.worked.retain(|key, _| {
                let name = key.strip_prefix(Kind::Server.prefix());
                name.is_none_or(|name| servers.iter().any(|(s, _)| s == name))
            });
        }
        let working = here.working().into_iter();
        state.worked.extend(working.map(|key| (key, now)));
        if let Some(servers) = &here.servers {
            // Any that never connected here has now been tried.
            state.older &= !servers.iter().all(|(_, up)| up.is_some());
        }
        state.worked.clone()
    }

    /// This machine's own note of `notes`, and whether it is one of the `unread`.
    fn own_of(&self, notes: &[Note], unread: &Unread) -> (Option<Note>, bool) {
        let own = notes.iter().find(|n| n.machine == self.place.machine);
        let lost = unread.iter().any(|(m, _)| *m == self.place.machine);
        (own.cloned(), lost)
    }

    /// Takes over what this machine's last note said worked, which a restart would forget. `fetched`
    /// says that the notes were just brought from the remote.
    fn recall_working(&self, fetched: bool) {
        let found = lock(&self.state).own_found.take();
        let listed = || {
            self.heard()
                .map(|(notes, unread)| self.own_of(&notes, &unread))
        };
        // One that couldn't be read may be readable by now: the vault can have given the key since.
        let found = found.filter(|(_, lost)| !fetched && !lost);
        let Some((own, lost)) = found.or_else(listed) else {
            // They are there, but git couldn't list them: nothing was taken over yet.
            return;
        };
        let mut state = lock(&self.state);
        state.lost = lost;
        // Unless the remote was read, it may have a later note than the one here.
        state.recalled |= fetched || state.read_ms > 0;
        let Some(own) = own else {
            return;
        };
        state.before = before(&own, &self.place.host);
        if !own.host.is_empty() && own.host != self.place.host {
            return;
        }
        let last = Before::from(&own);
        state.older = last.older;
        state.lost = last.lost;
        for (key, at) in last.worked {
            let kept = state.worked.entry(key).or_insert(at);
            *kept = at.max(*kept);
        }
    }

    /// This copy's note as things stand. The caller holds the repository.
    fn note(&self, now: u64, stopped: bool) -> Result<Note, String> {
        // It replaces the last one, so it says what that one did. Without a remote there is none.
        if !lock(&self.state).recalled && !self.place.remote.is_empty() {
            self.recall_working(true);
            if !lock(&self.state).recalled {
                return Err("the notes can't be listed".into());
            }
        }
        // Taken before the store is read: work that ends in between still reads as going on.
        let (mut acting, mut claims) = {
            let state = lock(&self.state);
            let claims = state.claims.iter();
            let claims = claims.map(|(key, c)| (key.clone(), (c.chat.clone(), c.began_ms)));
            (state.acting.clone(), claims.collect::<HashMap<_, _>>())
        };
        let since = now.saturating_sub(NOTE_WINDOW);
        let store = &self.store;
        let err = |e: ouro_arc::ArcError| e.to_string();
        let mut ended = Vec::new();
        let mut turns = store.recent_turns(since, NOTE_TURNS).map_err(err)?;
        // A full list starts at its oldest turn.
        let full = turns.len() >= NOTE_TURNS as usize;
        let oldest = turns.iter().filter_map(|t| t.started_ms).min();
        let turns_since_ms = oldest.filter(|_| full).unwrap_or(since);
        let given_up = store.list(KIND_GIVEN_UP).map_err(err)?.into_iter();
        let given_up = given_up
            .filter_map(|r| serde_json::from_value(r.body).ok())
            .filter(|g: &GivenUp| now.saturating_sub(g.at_ms) < FORGOTTEN)
            .collect();
        let acted_ms = turns.iter().filter_map(|t| t.started_ms).max();
        for turn in &mut turns {
            if let Some((_, began)) = claims.remove(&turn.key).filter(|_| turn.state != "done") {
                turn.state = "running".into();
                turn.started_ms = Some(began);
            }
            let Some((_, began)) = acting.remove(&turn.key) else {
                continue;
            };
            if turn.state == "queued" {
                turn.state = "running".into();
                turn.started_ms = Some(began);
            } else if turn.state != "running" {
                ended.push(turn.key.clone());
            }
        }
        for key in acting.keys() {
            // An old message, answered late: its turn is in the store, not in the note.
            let turn = store.turn_attempt(key).map_err(err)?;
            if turn.is_some_and(|t| t.attempts > 0 && t.status != ouro_arc::TurnStatus::Running) {
                ended.push(key.clone());
            }
        }
        acting.retain(|key, _| !ended.contains(key));
        acting.extend(claims);
        turns.extend(acting.into_iter().map(|(key, (chat, began))| RecentTurn {
            key,
            chat,
            started_ms: Some(began),
            state: "running".into(),
            trail: 0,
            call: 0,
            limit_ms: 0,
            went_out: None,
        }));
        let here = (self.here)();
        let worked = self.see_working(&here, now);
        let (before, older, lost) = {
            let state = lock(&self.state);
            (state.before.clone(), state.older, state.lost)
        };
        // Only what is linked now: a sense may have closed since it was looked at.
        let mut people_senses = here.people_senses;
        people_senses.retain(|id| here.senses.contains(id));
        for turn in turns.iter_mut().filter(|t| t.state == "running") {
            let progress = if let Some((session, progress)) = here.sessions.get(&turn.key) {
                let kept = store.session_history_blob_with_generation(session);
                turn.trail = kept.map_err(err)?.map_or(0, |h| h.generation);
                Some(progress)
            } else {
                here.others.get(&turn.chat)
            };
            if let Some(progress) = progress {
                turn.trail += progress.beats;
                turn.call = progress.call;
                turn.limit_ms = u64::try_from(progress.limit.as_millis()).unwrap_or(u64::MAX);
            }
        }
        let peer_warnings = peers::completed_warnings(store, since).unwrap_or_else(|error| {
            self.log.emit(
                TelemetryEvent::new("copies", "peer_warnings_unread", Level::Warn, now)
                    .attr("error", error.to_string()),
            );
            BTreeMap::new()
        });
        let mut receipts = store.list_habit_receipts(None).map_err(err)?;
        receipts.retain(|r| r.kind == "habit" && r.ran_at_ms >= since);
        for r in &mut receipts {
            r.summary.clear();
        }
        let mut tasks = store.list_scheduled_tasks().map_err(err)?;
        let mut handed = HashMap::new();
        for task in tasks.iter().filter(|t| t.enabled && t.one_shot) {
            let Some(due) = task.next_run_ms.filter(|due| *due <= now) else {
                continue;
            };
            let run = task_run(&task.id, due);
            let relays = store.reminder_handoffs(&run).map_err(err)?;
            if relays.outcome.is_some() {
                handed.insert(run, relays.forwarded);
            }
        }
        let requested: Vec<_> = lock(&self.state)
            .peers
            .values()
            .flat_map(|p| p.note.handed.values().flatten())
            .filter(|(machine, ..)| machine == &self.place.machine)
            .map(|(_, key, until)| (key.clone(), *until))
            .collect();
        let mut relay_answers = HashMap::new();
        let mut relay_submissions = Vec::new();
        for (send, start_before) in requested {
            // Sample live dispatch first. Once the deadline has passed, nothing
            // can start between this check and reading the durable result.
            if self.calls.sending(&send) {
                relay_answers.insert(send, ouro_arc::ReminderRelay::Waiting);
                continue;
            }
            let relays = store
                .reminder_handoffs(&format!("forwarded:{send}"))
                .map_err(err)?;
            let outcome = match relays.outcome {
                Some(outcome) => outcome,
                // The chat has it, and decides what to say.
                None if store.put_in_a_chat(&send).map_err(err)? => {
                    ouro_arc::ReminderRelay::Delivered
                }
                // A caller that stopped before receiving its answer can ask about a
                // direct send as well. A reaction or a queued tool result proves nothing.
                None => match store.get_side_effect(&send).map_err(err)? {
                    Some(row)
                        if row.action == ouro_sense_sdk::method::OUTBOUND
                            && row.receipt.is_some() =>
                    {
                        row.receipt.as_ref().map_or(
                            ouro_arc::ReminderRelay::Unconfirmed,
                            ouro_arc::ReminderRelay::from_receipt,
                        )
                    }
                    Some(row) if row.status == ouro_arc::SideEffectStatus::Attempted => {
                        ouro_arc::ReminderRelay::Waiting
                    }
                    // A request recorded before a crash isn't an accepted relay.
                    None if start_before.is_some_and(|until| now >= until) => {
                        ouro_arc::ReminderRelay::Unconfirmed
                    }
                    None if !store
                        .flag(&format!("reminder-unsent:{send}"))
                        .map_err(err)? =>
                    {
                        ouro_arc::ReminderRelay::Waiting
                    }
                    _ => ouro_arc::ReminderRelay::Unconfirmed,
                },
            };
            // Older copies must still be able to read this note. A relay submission
            // is not delivery evidence in the shared reminder protocol.
            let outcome = if outcome == ouro_arc::ReminderRelay::Submitted {
                relay_submissions.push(send.clone());
                ouro_arc::ReminderRelay::Unconfirmed
            } else {
                outcome
            };
            relay_answers.insert(send, outcome);
        }
        let watches = monitors::kept_here(store, &tasks);
        let watching = monitors::watched(
            store,
            &self.place.bundle,
            &tasks,
            store.flag(crate::PAUSE_CONTROL_FLAG).map_err(err)?,
            now,
        );
        let command_watches = self.watches_to_tell().map_err(err)?;
        // A watch or a handed-off job is told of only by its own machine.
        let owned = crate::heart::hand_off::owned(store, &tasks).map_err(err)?;
        tasks.retain(|t| {
            !paused_here(t)
                && !owned.contains(&t.id)
                && !crate::heart::hand_off::keeps_record(store, &t.id)
                && !monitors::of(store, &t.id).is_some_and(|m| m.wake_on != ouro_arc::WakeOn::Event)
        });
        // A copy can receive the file long after the turn leaves the note. Keep telling it
        // that the question was settled for as long as the file still names that pause.
        let mut pauses = HashSet::new();
        if tasks
            .iter()
            .any(|t| !t.enabled && t.id.starts_with(habit_pause::PREFIX))
        {
            pauses.extend(habit_pause::current(store).map_err(err)?.map(|(id, _)| id));
        }
        // Until the task is settled, how its run ended is not the last word on it.
        for t in tasks.iter().filter(|t| t.status == "running") {
            let mut runs = turns.iter_mut();
            if let Some(run) = runs.find(|r| r.chat == format!("scheduled:{}", t.id)) {
                run.state = "running".into();
            }
        }
        let without = {
            let mut state = lock(&self.state);
            let since = &mut state.without_since;
            since.retain(|sense, _| !here.senses.contains(sense));
            // A daemon that stops has closed its senses, which says nothing of them.
            for sense in HEARD_BY_EVERY_COPY.into_iter().filter(|_| !stopped) {
                if !here.senses.iter().any(|s| s == sense) {
                    since.entry(sense.into()).or_insert(now);
                }
            }
            let without = since.iter();
            let without = without
                .map(|(sense, since)| (sense.clone(), now.saturating_sub(*since)))
                .collect();
            // One that ended or was cancelled is told while another copy still has it open.
            tasks.retain(|t| {
                let mut theirs = state.peers.values().flat_map(|p| &p.note.tasks);
                let ran = t.last_run_ms.or(t.created_at_ms).unwrap_or_default();
                matches!(t.status.as_str(), "active" | "running")
                    || (crate::heart::untold::is_turn(&t.id) || crate::heart::left::is_turn(&t.id))
                        && now.saturating_sub(ran) < FORGOTTEN
                    || pauses.contains(habit_pause::pause_id(&t.id))
                    || t.status != "interrupted"
                        && theirs.any(|o| o.id == t.id && how_far(o) < how_far(t))
            });
            for key in ended {
                state.acting.remove(&key);
            }
            without
        };
        Ok(Note {
            machine: self.place.machine.clone(),
            name: self.place.name.clone(),
            host: self.place.host.clone(),
            at_ms: now,
            acted_ms,
            stopped,
            paused: store.flag(crate::PAUSE_CONTROL_FLAG).ok(),
            people_senses: Some(people_senses),
            senses: here.senses,
            without,
            asking: here.asking,
            serves: here.serves,
            on_cards: here.on_cards,
            turns,
            unfinished: self.left_open(now),
            finished: store
                .finished_for_others(now.saturating_sub(FORGOTTEN))
                .map_err(err)?,
            running_habits: Some(here.running_habits),
            conversation: None,
            words: None,
            cards_untold: false,
            receipts,
            peer_warnings,
            task_sources: store.task_sources(&tasks).map_err(err)?,
            tasks,
            handed,
            holding: store.held_reminders().map_err(err)?,
            relay_answers,
            relay_submissions,
            turns_since_ms,
            given_up,
            teams: here.teams,
            takes_calls: self.calls.made_here(),
            takes_files: self.calls.made_here(),
            takes_phone_calls: self.calls.made_here() && here.phones,
            takes_session_calls: self.calls.made_here(),
            takes_texts: self.calls.made_here(),
            answers: self.calls.made_here().then_some(here.answers),
            watches: self.calls.made_here().then_some(watches),
            watching,
            command_watches,
            takes_command_watches: !stopped
                && !store.flag(crate::PAUSE_CONTROL_FLAG).map_err(err)?
                && self.watch_ready.load(Ordering::SeqCst),
            // Two unrelated backups can both say "machine unknown". That
            // placeholder is local evidence, not a shared machine identity.
            losses: {
                let mut losses = store.machine_losses().map_err(err)?;
                losses.remove(ouro_arc::UNKNOWN_MACHINE);
                losses
            },
            cancels: cancels::ids(store).map_err(err)?.into_iter().collect(),
            refusals: store.refusals(NOTE_REFUSALS).map_err(err)?,
            takes_cancels: true,
            addresses: here.addresses,
            shown: self.shown_lately(now),
            sends: Some(self.sends_here(now)),
            ends_told: peers::endings(&self.place.bundle, now)
                .into_iter()
                .filter(|end| end.quiet.is_none())
                .map(|end| EndTold {
                    key: end.key,
                    ends_ms: end.ends_ms,
                    told_ms: end.at_ms,
                })
                .collect(),
            worked: Some(worked),
            lately: here.lately,
            before,
            older,
            lost,
        })
    }

    /// Publishes this copy's note, for a caller that waits for it.
    fn publish(&self, stopped: bool) -> Result<(), String> {
        // Beside a look at the cards, stopping takes no longer than one command may, or two when a tool's note is on its way: it
        // used to wait for that first, and now goes again if that got there just before it.
        let all = match stopped {
            true if self.under_way.load(Ordering::SeqCst) == 0 => 1,
            true => 2,
            false => WAITED_FOR,
        };
        let all = self.git_limit * all;
        let whose = match stopped {
            true => NoteFor::Goodbye,
            false => NoteFor::Caller,
        };
        self.publish_within(self.git_limit, all, whose).map(|_| ())
    }

    /// Publishes this copy's note for a round of the beat.
    fn publish_round(&self) -> Result<bool, String> {
        self.publish_within(self.remote_limit, self.remote_limit, NoteFor::Round)
    }

    /// Publishes this copy's note, unless a trip to the remote takes longer than `each` or they
    /// take longer than `all`. Whether it told the others something that now waits for a read.
    fn publish_within(
        &self,
        each: Duration,
        all: Duration,
        whose: NoteFor,
    ) -> Result<bool, String> {
        let stopped = whose == NoteFor::Goodbye;
        let time = remote::Time::new(each, all);
        let (unread, asked) = {
            let mut state = lock(&self.state);
            state.rounds_asked += 1;
            let unread = !state.recalled && state.read_ms == 0;
            (unread, state.rounds_asked)
        };
        if unread && !self.place.remote.is_empty() {
            // It replaces this machine's last note, and may be written before the first beat has
            // read that, as when a machine is declared lost while the vault is asked for the key.
            key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
            self.look_at_remote(time, stopped)?;
        }
        let looked = self.look_first(whose)?;
        let note = {
            let _git = self.git_for_note(stopped);
            let covers = {
                let state = lock(&self.state);
                if whose == NoteFor::Round && asked <= state.rounds_noted {
                    return Err("another round's note says it".into());
                }
                state.rounds_asked
            };
            let now = self.clock.now_ms();
            let claims = lock(&self.state).claims_at(Stage::Untold);
            let note = self.note(now, stopped)?;
            let note = self.make_ready(note, now, claims, &looked)?;
            lock(&self.state).rounds_noted = covers;
            note
        };
        // What it took to get it ready leaves the push as long as it ever had, unless a daemon that
        // stops had to read first.
        let time = match stopped && unread {
            true => time,
            false => remote::Time::new(each, all),
        };
        let told = self.send(note, time);
        if !stopped {
            self.tidy_when_due();
        }
        told
    }

    /// Asks git what a note needs to know. The caller doesn't hold the repository.
    fn look_first(&self, whose: NoteFor) -> Result<Looked, String> {
        let email = match &self.handed {
            Some(_) => String::new(),
            None => self.address(&self.stop, whose == NoteFor::Goodbye)?,
        };
        let limit = match whose {
            NoteFor::Round => self.git_limit,
            NoteFor::Caller | NoteFor::Goodbye => cards::LOOK_LIMIT,
        };
        // Without the daemon a note tells of no cards.
        let cards = match self.calls.daemon() {
            Some(_) => self.look_at_cards(limit),
            None => (Vec::new(), None),
        };
        Ok(Looked { email, cards })
    }

    /// Makes `note`, written at `now` with these `claims`, ready to go out. It starts no git. The
    /// caller holds the repository.
    fn make_ready(
        &self,
        note: Note,
        now: u64,
        claims: Vec<(String, u64)>,
        looked: &Looked,
    ) -> Result<remote::Outgoing<'_>, String> {
        let key = key(&self.place.bundle).ok_or("state/copies.key can't be read")?;
        let words = self.keep_words(now, &key, looked);
        let note = Note {
            // Without the daemon there is nobody to tell of the chats and cards again.
            conversation: words
                .as_ref()
                .map(|kept| kept.id.clone())
                .or(note.conversation),
            ..note
        };
        let text = seal(&note, &key).ok_or("the note can't be encrypted")?;
        // The remote can show it from here on, even if the reply is lost.
        let told = note.unfinished.iter().map(|u| u.key.clone());
        lock(&self.state).back.tells(told, now);
        // The remote can show the note before push returns, even if the reply is lost.
        for (sense, ms) in &note.without {
            if *ms >= SILENT {
                let mut state = lock(&self.state);
                state.told_ms.remove(sense);
                let until = now.saturating_add(FRESH_ABSENCE);
                let absence = Absence::Pending(until);
                state.absences.insert(sense.clone(), absence);
            }
        }
        let commit = if let Some(handed) = &self.handed {
            lock(handed).insert(self.place.machine.clone(), (now / 1_000, text));
            String::new()
        } else {
            let objects = objects::Objects::of(&self.place.repo())?;
            objects.commit(&objects.tree(None)?, &looked.email, wall_s(), &text)?
        };
        let number = {
            let mut state = lock(&self.state);
            state.notes_written += 1;
            let number = state.notes_written;
            state.written.insert(number, commit.clone());
            state.written.retain(|n, _| n + WRITTEN > number);
            let every = match state.tidied_partly {
                true => TIDY_AGAIN,
                false => TIDY_EVERY,
            };
            state.tidy_due |= number % every == TIDY_FIRST;
            number
        };
        Ok(remote::Outgoing {
            number,
            now,
            commit,
            stopped: note.stopped,
            words: words.and_then(|kept| kept.commit),
            claims,
            senses: note.senses,
            teams: note.teams,
            worked: note.worked.unwrap_or_default().into_keys().collect(),
            _under_way: self.under_way(),
        })
    }

    /// Every copy's note as last heard, as [`read_notes`] gives them.
    fn heard(&self) -> Option<(Vec<Note>, Unread)> {
        let Some(handed) = &self.handed else {
            return read_notes(&self.place);
        };
        let handed = lock(handed);
        let lines = handed
            .iter()
            .filter(|(kept, _)| !kept.starts_with(WORDS))
            .map(|(machine, (at, text))| format!("{REFS}{machine} {at} {text}\n"));
        unseal_notes(&self.place, &lines.collect::<String>()).ok()
    }

    /// Reads the other copies' notes, and takes in the runs they tell of.
    fn read(&self, connected: &[String], limit: Duration) -> Result<(), String> {
        let read = {
            // Only for a moment, so no chat needs to go first.
            let _git = lock(&self.git);
            self.begin_read()
        };
        // Until it is back, one this slow is no better than one that failed.
        let time = remote::Time::new(limit, limit);
        let fetched = self.fetch_notes(&read, time, &self.stop, &|ran| {
            if ran >= self.git_limit && !read.slow.replace(true) {
                let now = self.clock.now_ms();
                lock(&self.state).lose_remote(&read, connected, now);
            }
        });
        if self.stop.load(Ordering::SeqCst) {
            return Err("git: stopped".into());
        }
        if fetched.is_ok() && self.overtaken(&read) {
            return Ok(());
        }
        let came = fetched.and_then(|()| self.look_over(&read));
        let took_in = self.take_in(self.git_after_chats(), &read, came, Reader::Beat(connected));
        drop(read);
        self.tidy_when_due();
        took_in
    }

    /// Takes in what `read` brought, or what was here already if it failed and that wasn't yet.
    fn take_in(
        &self,
        _git: MutexGuard<'_, ()>,
        read: &remote::Reading,
        came: Result<Option<remote::Came>, String>,
        reader: Reader,
    ) -> Result<(), String> {
        let from = read.from;
        if matches!(came, Ok(Some(_))) && self.overtaken(read) {
            return Ok(());
        }
        let kept = came.and_then(|came| {
            let latest = came.as_ref().map(|came| self.keep_what_came(read, came));
            Ok((latest.transpose()?, came))
        });
        let (fetched, heard, words) = match kept {
            Ok((Some(true), Some(came))) => (Ok(()), came.notes, came.words),
            Ok((_, None)) => {
                // Notes handed over bring no records, so there is nothing to be unsure of.
                self.learn_owners(from, channels::Owners::default());
                (Ok(()), self.heard(), remote::Words::new())
            }
            Ok(_) => (Ok(()), self.heard(), remote::Words::new()),
            // Offline, what was last read still says who is around.
            Err(why) if self.has_all_that_came() => {
                let unread = lock(&self.state).unread.clone();
                (Err(why), Some((Vec::new(), unread)), remote::Words::new())
            }
            Err(why) => (Err(why), self.heard(), remote::Words::new()),
        };
        let fetched = fetched.and_then(|()| match heard {
            Some(_) => Ok(()),
            None => Err("the notes can't be listed".to_string()),
        });
        let (mut notes, mut unread) = heard.unwrap_or_default();
        {
            let mut state = lock(&self.state);
            let found = fetched.is_ok() && state.noted_ms == 0;
            state.own_found = found.then(|| self.own_of(&notes, &unread));
        }
        let losses = self.learn_losses(&notes).map_err(|error| {
            self.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "loss_not_applied",
                    Level::Error,
                    self.clock.now_ms(),
                )
                .attr("error", error.to_string()),
            );
            error.to_string()
        })?;
        // What fails here is tried again at the next beat.
        let unsaved = |what: &'static str| {
            move |error: ouro_arc::ArcError| {
                self.log.emit(
                    TelemetryEvent::new("copies", what, Level::Error, self.clock.now_ms())
                        .attr("error", error.to_string()),
                );
            }
        };
        let cancel_unsaved = unsaved("watch_cancel_not_applied");
        let _ = self.learn_cancels(&notes).map_err(cancel_unsaved);
        for note in notes.iter().filter(|n| n.machine != self.place.machine) {
            let learned = self.store.learn_refusals(&note.refusals);
            let _ = learned.map_err(unsaved("refusals_not_learned"));
        }
        self.read_conversations(&mut notes, &words);
        let now = self.clock.now_ms();
        let (mut receipts, mut done, mut shown) = (Vec::new(), Vec::new(), Vec::new());
        let mut warnings = BTreeMap::<String, u64>::new();
        let first = lock(&self.state).noted_ms == 0;
        let before = first.then(|| self.sends_before(&notes, now));
        let mut state = lock(&self.state);
        for send in before.into_iter().flatten() {
            state.sending.entry(send.key().into()).or_insert(send);
        }
        unread.retain(|(m, at)| *m != self.place.machine && now.saturating_sub(*at) < FORGOTTEN);
        state.unread = unread;
        let mut relay_answers = Vec::new();
        let known_here = notes.iter().any(|n| n.machine == self.place.machine);
        for mut note in notes {
            if note.machine == self.place.machine {
                if state.noted_ms == 0 {
                    let told = note.unfinished.iter().map(|u| u.key.clone());
                    state.back.was_heard(note.at_ms.min(now), told);
                    // What it was without before it restarted, it still is until that connects.
                    for (sense, ms) in &note.without {
                        let since = note.at_ms.min(now).saturating_sub(*ms);
                        state.without_since.entry(sense.clone()).or_insert(since);
                        // Another copy may still go by this note, as when this one wrote it.
                        let until = note.at_ms.min(now).saturating_add(FRESH_ABSENCE);
                        if *ms >= SILENT && now < until {
                            let absence = Absence::Pending(until);
                            state.absences.entry(sense.clone()).or_insert(absence);
                        }
                    }
                }
                continue;
            }
            if fetched.is_ok()
                && !note.stopped
                && now.checked_sub(note.at_ms).is_some_and(|age| age < SILENT)
            {
                for (id, &at) in &note.peer_warnings {
                    if at <= note.at_ms {
                        let latest = warnings.entry(id.clone()).or_default();
                        *latest = (*latest).max(at);
                    }
                }
            }
            receipts.extend(note.receipts.iter().cloned());
            for (send, status) in &note.relay_answers {
                if *status != ouro_arc::ReminderRelay::Waiting {
                    let status = if *status == ouro_arc::ReminderRelay::Unconfirmed
                        && note.relay_submissions.contains(send)
                    {
                        ouro_arc::ReminderRelay::Submitted
                    } else {
                        *status
                    };
                    relay_answers.push((note.machine.clone(), send.clone(), status));
                }
            }
            let ran = note.turns.iter().filter(|t| t.state == "done");
            done.extend(ran.map(|t| t.key.clone()));
            shown.push((note.name.clone(), note.shown.clone()));
            if let Some(before) = losses.get(&note.machine) {
                note.drop_old_watches(*before);
            }
            match state.peers.get_mut(&note.machine) {
                // A note published to announce a send may carry the same time as the one before.
                Some(peer) if peer.note.at_ms == note.at_ms && peer.note.sends == note.sends => {
                    if let Some(before) = losses.get(&note.machine) {
                        peer.note.drop_old_watches(*before);
                    }
                    peer.note.conversation = note.conversation;
                    peer.note.words = note.words;
                }
                Some(peer) => {
                    *peer = Peer::new(note, now, Some(peer));
                }
                None => {
                    let moved_ms = now.min(note.at_ms);
                    let mut peer = Peer::new(note, moved_ms, None);
                    peer.found_ms = now;
                    state.peers.insert(peer.note.machine.clone(), peer);
                }
            }
        }
        let _ = self
            .settle_cancels(state.peers.values())
            .map_err(cancel_unsaved);
        let others = state.heard_within(now, FORGOTTEN);
        if known_here && !others && state.noted_ms == 0 {
            state.settle_until = 0;
        }
        // A later read, back before this one, has told more of the remote than this one can.
        let latest = read.number() > state.heard_read;
        if latest && fetched.is_ok() {
            // Back from sleep or an outage: the others may be back only now too.
            if others && from.saturating_sub(state.read_ms) >= SILENT {
                state.settle_until = now + SETTLE;
            }
            state.heard_read = read.number();
            state.read_ms = from;
            state.heard_noted = read.noted;
            state.move_claims(read.told.clone(), Stage::Heard);
            state.blind_since = None;
            state.acts_blind = false;
            if !read.slow.get() {
                state.slow_since = None;
            }
        }
        let connected = match reader {
            Reader::Beat(connected) => connected,
            // A chat's shorter read may only have run out of time. The next beat's says.
            Reader::Chat => &[],
        };
        // A read cut off because this copy stops says nothing of the remote.
        if fetched.is_err()
            && !self.stop.load(Ordering::SeqCst)
            && matches!(reader, Reader::Beat(_))
        {
            state.lose_remote(read, connected, now);
        }
        // Only a read started once the others can know the sense is back can release it: one of
        // them may have connected it too, and told of it since an earlier read. Time asleep alone
        // isn't an outage, and a failed push mustn't strand a returning listener.
        for sense in connected.iter().filter(|_| latest && fetched.is_ok()) {
            let Some(absence) = state.absences.get(sense) else {
                continue;
            };
            let alone = state.told_and_read(sense, 0)
                && state.unread.is_empty()
                && (state.alone(now) || state.alone_hears(sense, now));
            let silent = matches!(absence, Absence::Checked { at, .. } if from.saturating_sub(*at) >= SILENT);
            if alone || silent {
                state.absences.remove(sense);
            } else if matches!(absence, Absence::Pending(until) if from >= *until) {
                // A text can arrive before this read but be judged only afterwards.
                let queued = state
                    .peers
                    .values()
                    .filter(|p| p.alive(now) && p.note.senses.contains(sense))
                    .flat_map(|p| &p.note.turns)
                    .filter(|t| t.state == "queued")
                    .map(|t| answers(&t.key).to_owned())
                    .collect();
                state
                    .absences
                    .insert(sense.clone(), Absence::Checked { at: now, queued });
            }
        }
        let blind = state.misses_word(now) && !state.unsure(now) && !state.acts_blind;
        state.acts_blind |= blind;
        let last_note = state.peers.values().map(|p| p.note.at_ms).max();
        drop(state);
        if let Err(error) = peers::remember_warnings(&self.place.bundle, now, warnings) {
            self.log.emit(
                TelemetryEvent::new("copies", "peer_warnings_unrecorded", Level::Warn, now)
                    .attr("error", error.to_string()),
            );
        }
        if fetched.is_ok() {
            self.tell_takeovers();
        }
        for (machine, send, status) in relay_answers {
            self.store
                .settle_forwarded_reminder(&machine, &send, status)
                .map_err(|e| e.to_string())?;
        }
        if let Some(at) = last_note.filter(|_| blind) {
            self.log.emit(
                TelemetryEvent::new("copies", "acting_without_remote", Level::Warn, now)
                    .attr("notes_age_s", now.saturating_sub(at) / 1_000)
                    .attr(
                        "message",
                        "can't read the other copies' notes, so work may be done twice",
                    ),
            );
        }
        for (on, texts) in shown {
            self.keep_shown(&on, texts, now);
        }
        for r in receipts {
            if self
                .store
                .get_record(ouro_arc::KIND_HABIT_RECEIPTS, &r.id)
                .is_ok_and(|known| known.is_none())
            {
                let _ = self.store.record_habit_receipt(&r);
            }
        }
        // A run this copy was cut off in is over once another has done it: gone on with here, it
        // would be done twice, in place of the one due then.
        for key in done {
            let session = key.rsplit_once(':').map_or("", |(session, _)| session);
            if self
                .store
                .cut_off_turns(session)
                .is_ok_and(|cut_off| cut_off.iter().any(|(k, _)| *k == key))
            {
                let _ = self.store.complete_turn(&key);
            }
        }
        fetched
    }

    /// Gives up the runs of `session` a restart cut off so long ago that the others' notes can't
    /// show whether one of them finished it, and returns their keys. Gone on with, such a run
    /// could be done twice; the next one goes ahead as usual. Only for work that comes round
    /// again: a one-shot task is told as ended for as long as any copy has it open.
    pub fn give_up_old_runs(&self, session: &str) -> ouro_arc::Result<Vec<String>> {
        let now = self.clock.now_ms();
        let known_since = {
            let state = lock(&self.state);
            let others = state.peers.values();
            others
                .filter(|p| now.saturating_sub(p.moved_ms) < FORGOTTEN)
                .map(|p| p.note.turns_since_ms.max(now.saturating_sub(NOTE_WINDOW)))
                .max()
        };
        let mut given_up = Vec::new();
        let Some(known_since) = known_since else {
            return Ok(given_up);
        };
        for (key, ran_ms) in self.store.cut_off_turns(session)? {
            if ran_ms >= known_since {
                continue;
            }
            let why = "a restart cut this run off too long ago to tell whether another copy \
                       finished it, so it was given up; the next one runs as usual";
            self.store.fail_turn(&key, why, 0)?;
            let when = key.rsplit(':').next();
            let gone = GivenUp {
                what: session.into(),
                due_ms: when.and_then(|at| at.parse().ok()).unwrap_or(ran_ms),
                at_ms: now,
            };
            self.store
                .put_record(KIND_GIVEN_UP, &key, &serde_json::to_value(gone)?)?;
            given_up.push(key);
        }
        Ok(given_up)
    }

    /// Whether this copy runs the due habit `id` now. When it does, [`Self::habit_ended`] says
    /// so once the run is on record. `home` is the machine the habit says it belongs to.
    pub fn runs_habit(&self, id: &str, home: Option<&str>) -> bool {
        let key = format!("habit:{id}");
        self.turn_of(&key, &key, None, home, Asks::First) == Some(Say::Act)
    }

    pub fn habit_ended(&self, id: &str) {
        self.ended(&format!("habit:{id}"));
    }

    /// Habits another live copy says are running, from notes this copy has read recently.
    /// Reading this does not ask for ownership or change the takeover decision.
    pub(crate) fn running_habits(&self) -> Vec<String> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        if now.saturating_sub(state.read_ms) >= SILENT {
            return Vec::new();
        }
        state
            .peers
            .values()
            .filter(|p| p.alive(now))
            .flat_map(|p| {
                p.note.running_habits.clone().unwrap_or_else(|| {
                    p.note
                        .turns
                        .iter()
                        .filter(|t| t.state == "running" && t.key != t.chat)
                        .filter_map(|t| t.chat.strip_prefix("habit:").map(str::to_string))
                        .collect()
                })
            })
            .collect()
    }

    /// How long the copies may take to agree on which of them runs a due habit: each one's turn to
    /// act, and a beat each for its word to go out and to be read. One that has just stopped is
    /// waited for, since it may only be starting again.
    pub(crate) fn habits_take_ms(&self) -> u64 {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let near = (state.peers.values()).filter(|p| now.saturating_sub(p.moved_ms) < SILENT);
        let (mut others, mut stopped) = (0, false);
        for peer in near {
            others += 1;
            stopped |= peer.note.stopped;
        }
        match others {
            0 => 0,
            _ if stopped => SILENT.max(others * TURN_TO_ACT + 2 * BEAT),
            _ => others * TURN_TO_ACT + 2 * BEAT,
        }
    }

    /// Why an unstarted habit waits on copy coordination, without asking for ownership.
    pub(crate) fn habit_waits(&self) -> ouro_arc::Result<BTreeMap<String, String>> {
        let habits = self.store.list(ouro_arc::KIND_HABITS)?;
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        Ok(habits
            .into_iter()
            .filter_map(|rec| {
                let key = format!("habit:{}", rec.id);
                if state.acting.contains_key(&key) {
                    return None;
                }
                let home = rec.body["frontmatter"]["machine"]
                    .as_str()
                    .filter(|home| !is_home(home, &self.place.machine, &self.place.name));
                let why = if let Some((home, why)) =
                    home.and_then(|h| state.cant_hear(h, now).map(|w| (h, w)))
                {
                    format!("waiting for its home machine `{home}`: {why}")
                } else if state.unsure(now) {
                    "waiting for copy coordination to settle".to_string()
                } else if let Some(home) = home.filter(|home| {
                    state.peers.values().any(|p| {
                        is_home(home, &p.note.machine, &p.note.name)
                            && (p.alive(now) || state.read_ms.saturating_sub(p.moved_ms) < SILENT)
                    })
                }) {
                    format!("waiting for its home machine `{home}`")
                } else if state.asked.contains_key(&key) {
                    "waiting for its turn among the agent's copies".to_string()
                } else {
                    return None;
                };
                Some((rec.id, why))
            })
            .collect())
    }

    /// Work begun with [`Say::Act`] whose end the store doesn't show has ended.
    fn ended(&self, key: &str) {
        let mut state = lock(&self.state);
        state.acting.remove(key);
        Self::forget_ended_takeover(&mut state, key);
        drop(state);
        self.kick();
    }

    /// Whether another copy finished the run `key` ([`task_run`]).
    pub fn ran(&self, key: &str) -> bool {
        self.done(key)
    }

    /// Whether another copy finished the run `key`, or took it up after this one began it at
    /// `began_ms`. Of two that both hold it, only the first gives way. `None` until the notes have
    /// been read since `since_ms`; like [`State::unsure`], not for ever.
    pub(crate) fn taken_over(&self, key: &str, began_ms: u64, since_ms: u64) -> Option<bool> {
        let now = self.clock.now_ms();
        let mut state = lock(&self.state);
        if state.heard_within(now, FORGOTTEN)
            && state.read_ms < since_ms
            && now.saturating_sub(since_ms) < SETTLE
        {
            drop(state);
            self.kick();
            return None;
        }
        let over = state.peers.values().any(|p| {
            p.note.turns.iter().any(|t| {
                let later = t.started_ms.is_some_and(|at| at > began_ms);
                t.key == key && (t.state == "done" || t.state == "running" && later && p.alive(now))
            })
        });
        if over {
            // Else this copy would take it straight back.
            state.acting.remove(key);
        }
        Some(over)
    }

    /// The other copies as this one last heard them.
    pub fn others(&self) -> Vec<Other> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let peers = state.peers.values();
        let others = peers.map(|p| Other {
            machine: p.note.machine.clone(),
            name: p.note.name.clone(),
            quiet_ms: now.saturating_sub(p.moved_ms),
            stopped: p.note.stopped,
            teams: p.note.teams.clone(),
        });
        others.collect()
    }

    /// What the other copies were doing and had said when this one last heard them. One that has
    /// been silent for [`FORGOTTEN`] is left out.
    pub(crate) fn elsewhere(&self) -> Vec<There> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let peers = state.peers.values();
        let peers = peers.filter(|p| now.saturating_sub(p.moved_ms) < FORGOTTEN);
        let mut there: Vec<_> = peers
            .map(|p| There {
                machine: p.note.machine.clone(),
                name: p.note.name.clone(),
                heard_ms: p.moved_ms,
                stopped: p.note.stopped,
                alive: p.alive(now),
                lately: p.note.lately.clone(),
            })
            .collect();
        there.sort_by(|a, b| a.name.cmp(&b.name));
        there
    }

    /// What the watches the other copies keep are for, each with its machine's name.
    pub(crate) fn watching(&self) -> Vec<(String, Watched)> {
        let (now, cancelled) = (self.clock.now_ms(), self.cancelled_unheard());
        let state = lock(&self.state);
        let up = state.peers.values().filter(|p| p.alive(now));
        let on = |p: &Peer| {
            let watches = p.note.watching.iter().cloned();
            watches
                .filter(|w| !cancelled.contains(&w.id) || !p.note.takes_cancels)
                .map(|w| (p.note.name.clone(), w))
                .collect::<Vec<_>>()
        };
        up.flat_map(on).collect()
    }

    /// The repositories of the desks that Desk's work starter serves where the other copies run.
    /// It goes on while the daemon there stops or restarts, so only one not heard of for long is
    /// left out, unless `ever`.
    pub(super) fn desks_served(&self, ever: bool) -> Vec<String> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let heard = state.peers.values();
        let heard =
            heard.filter(|p| ever || now.saturating_sub(p.moved_ms) < super::left::STARTER_MS);
        heard.flat_map(|p| p.note.serves.iter().cloned()).collect()
    }

    /// The cards something is on where the other copies run.
    pub(crate) fn on_cards(&self) -> Vec<String> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let up = state.peers.values().filter(|p| p.alive(now));
        up.flat_map(|p| p.note.on_cards.iter().cloned()).collect()
    }

    /// Whether this copy read the others' notes lately and knows what they are doing.
    pub fn observing(&self) -> bool {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        !state.unsure(now) && now.saturating_sub(state.read_ms) < SILENT
    }

    /// Whether this copy read the others' notes lately. `None` when it hasn't yet and is
    /// still settling after a start: that says nothing of whether it can.
    pub fn reads_notes(&self) -> Option<bool> {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let read = now.saturating_sub(state.read_ms) < SILENT;
        (read || now >= state.settle_until).then_some(read)
    }

    /// Where this copy stands, as far as it knows, in doing `what` once for all of them.
    pub fn turn(&self, what: &str) -> Turn {
        let now = self.clock.now_ms();
        let own = place_in_line(&self.place.machine, what);
        let state = lock(&self.state);
        let mut up = state.peers.values().filter(|p| p.alive(now));
        if state.unsure(now) {
            Turn::Unsure
        } else if state.unread.is_empty() && !state.heard_within(now, FORGOTTEN) {
            Turn::Alone
        } else if up.all(|p| own < place_in_line(&p.note.machine, what)) {
            Turn::First
        } else {
            Turn::Later
        }
    }

    /// Has the note go out now.
    pub(crate) fn kick(&self) {
        *lock(&self.kicked.0) = true;
        self.kicked.1.notify_all();
    }

    /// Brings this copy's tasks up to date with what the others say of them.
    pub fn take_in_tasks(&self) -> ouro_arc::Result<()> {
        let theirs = {
            let state = lock(&self.state);
            let mut theirs = Vec::new();
            for note in state.peers.values().map(|p| &p.note) {
                for task in &note.tasks {
                    let mut task = task.clone();
                    if task.status == "running" {
                        // The run may not end, so it is known here as still to do.
                        let session = format!("scheduled:{}", task.id);
                        let run = note.turns.iter().find(|t| t.chat == session);
                        let due = run.and_then(|t| t.key.rsplit(':').next()?.parse().ok());
                        task.next_run_ms = due.or(task.next_run_ms);
                        task.last_run_ms = None;
                        task.enabled = true;
                        task.status = "active".into();
                    }
                    task.claim_token = None;
                    task.claimed_at_ms = None;
                    let source = note.task_sources.get(&task.id).cloned();
                    theirs.push((task, source));
                }
            }
            theirs
        };
        for (task, source) in theirs {
            // One that fails must not keep the other tasks out; the next pass tries again.
            let learn = |task: &ScheduledTask| {
                if let Some(source) = &source {
                    let _ = self.store.learn_task_source(task, source);
                }
            };
            match self.store.get_scheduled_task(&task.id)? {
                Some(known) => {
                    // It may have come first from a copy whose build drops the source.
                    learn(&task);
                    let ended = |t: &ScheduledTask| !t.enabled || t.status != "active";
                    let further = how_far(&task) > how_far(&known.body)
                        && (!paused_here(&known.body) || ended(&task));
                    // A build from before tasks said it, or a database copied from one, can't
                    // tell which machine made the task; the other copy may.
                    let machine_id = known.body.machine_id.clone().or(task.machine_id.clone());
                    let mut now = if further { task } else { known.body.clone() };
                    now.machine_id = machine_id;
                    if known.body.status != "running" && now != known.body {
                        let (id, gen_) = (&known.id, known.generation);
                        if now.status == "cancelled" && known.body.status != "cancelled" {
                            asks::note_cancel(&self.store, id, &self.place.machine)?;
                        }
                        let body = serde_json::to_value(&now)?;
                        self.store
                            .cas_update(KIND_SCHEDULED_TASKS, id, gen_, &body)?;
                    }
                }
                None => {
                    // Task notes can arrive before the file. Leave the question with its sender
                    // until this copy can verify the pause, but always learn a final decision.
                    if task.enabled
                        && task.id.starts_with(habit_pause::PREFIX)
                        && !habit_pause::current(&self.store)?
                            .any(|(id, _)| id == habit_pause::pause_id(&task.id))
                    {
                        continue;
                    }
                    self.store.create_scheduled_task(&task)?;
                    learn(&task);
                }
            }
        }
        Ok(())
    }

    /// Whether this copy does the work `key` of `chat` now. Work with a `home` is that machine's
    /// for as long as its note is fresh and `sense` is connected there, and any copy's once this
    /// one has read the notes and seen it go quiet. `None` while the other copies are being told
    /// that this one is on it, which takes one exchange of notes.
    fn turn_of(
        &self,
        key: &str,
        chat: &str,
        sense: Option<&str>,
        home: Option<&str>,
        asks: Asks,
    ) -> Option<Say> {
        // An answer that never left its home machine can still be given here, and one that may
        // have left can't.
        let over = |state: &State, note: &Note, t: &RecentTurn| match t
            .went_out
            .filter(|_| home.is_some())
        {
            Some(went_out) => went_out,
            None => state.is_done(note, t),
        };
        let asking = sense.is_some() && {
            let here = (self.here)().asking;
            here.iter().any(|c| same_chat(c) == same_chat(chat))
        };
        let mut state = lock(&self.state);
        let message = answers(key);
        let left = (home.is_some() || key != message) && state.is_left(message);
        // Decide completion and priority from the same read of the notes.
        if state.peers.values().any(|p| {
            p.note.handed.contains_key(key)
                || p.note
                    .holding
                    .get(key)
                    .is_some_and(|caller| caller != &self.place.machine)
        }) {
            self.unclaim(&mut state, key);
            return Some(Say::Wait);
        }
        let is_over = match left {
            true => state.left_is_answered(message),
            false => state.any_says(key, |note, t| over(&state, note, t)),
        };
        if is_over {
            self.unclaim(&mut state, key);
            return Some(Say::Done);
        }
        let now = self.clock.now_ms();
        if asks != Asks::First {
            // What this copy said of an earlier try doesn't make it the one to do it now.
            state.acting.remove(key);
        }
        if state.acting.contains_key(key) {
            return Some(Say::Act);
        }
        // Work asked about long ago is asked about afresh.
        state
            .asked
            .retain(|_, (_, last, _)| now.saturating_sub(*last) < 2 * MINUTE);
        let (first, heard) = {
            let asked = state.asked.entry(key.into()).or_insert((now, now, now));
            asked.1 = now;
            (asked.0, asked.2)
        };
        let own = place_in_line(&self.place.machine, chat);
        let at_home = |id: &str, name: &str| home.is_some_and(|home| is_home(home, id, name));
        let home_here = at_home(&self.place.machine, &self.place.name);
        let away = home.filter(|_| !home_here);
        // A person's message that only this copy seems to hear.
        let shared = sense.filter(|_| home.is_none());
        let alone = shared.filter(|s| state.alone_hears(s, now));
        let ours = alone.is_some_and(|s| state.told_and_read(s, heard));
        let returning = shared.and_then(|s| state.absences.get(s));
        if matches!(returning, Some(Absence::Pending(_)))
            || state.unsure(now) && !ours
            || away.is_some_and(|home| state.cant_hear(home, now).is_some())
        {
            let refresh = matches!(returning, Some(Absence::Pending(until)) if now >= *until)
                && state.blind_since.is_none();
            // Its turn to act is counted from when it can tell.
            state.asked.insert(key.into(), (now, now, heard));
            self.unclaim(&mut state, key);
            drop(state);
            if refresh || alone.is_some() {
                self.kick();
            }
            return Some(Say::Wait);
        }
        let queued_on_return = matches!(returning, Some(Absence::Checked { queued, .. }) if queued.contains(answers(key)));
        let (mut ahead, mut on_it) = (0, false);
        for peer in state.peers.values() {
            let home_there = at_home(&peer.note.machine, &peer.note.name)
                && sense.is_none_or(|s| peer.has_sense(s));
            // Whether work's own machine went quiet shows only in a look at the notes: with the
            // remote just lost, time passes here and not there.
            let seen = if home_there { state.read_ms } else { now };
            // One that stopped on purpose may only be starting again, as for an update.
            let back_soon = home_there && seen.saturating_sub(peer.moved_ms) < SILENT;
            if !peer.alive(now) && !back_soon {
                continue;
            }
            match peer.still(chat, seen) {
                Some(still) if still < SILENT => on_it = true,
                // It hangs, so it is no reason to wait.
                Some(_) => continue,
                None => on_it |= home_there && !home_here,
            }
            let has = |asking: &[String]| asking.iter().any(|c| same_chat(c) == same_chat(chat));
            // The word on an approval goes to the copy that asked for it.
            let before = match (has(&peer.note.asking), asking) {
                (true, false) => true,
                (false, true) => false,
                _ if home_here && !home_there => false,
                _ => {
                    place_in_line(&peer.note.machine, chat) < own
                        && sense.is_none_or(|s| peer.note.senses.iter().any(|has| has == s))
                }
            };
            // A later listener can take over on our first fresh read. Yield only an
            // overlapping, queued text to that listener, never in both directions.
            if !before
                && queued_on_return
                && sense.is_some_and(|s| peer.note.senses.iter().any(|has| has == s))
            {
                on_it |= peer
                    .note
                    .turns
                    .iter()
                    .any(|t| t.state == "queued" && answers(&t.key) == answers(key));
            }
            ahead += u64::from(before);
        }
        if on_it {
            // Should it stop before it is done, the wait begins there.
            state.asked.insert(key.into(), (now, now, heard));
            self.unclaim(&mut state, key);
            return Some(Say::Wait);
        }
        if asks != Asks::Now && now.saturating_sub(first) < ahead * TURN_TO_ACT {
            self.unclaim(&mut state, key);
            return Some(Say::Wait);
        }
        // The first in line answers a person at once. Any other work can wait for a fresh look:
        // another copy may have done it while this one was busy.
        let person_waits = sense.is_some() && home.is_none();
        let look = ahead > 0 || (!person_waits && state.heard_within(now, SILENT));
        // A copy whose turns are all busy lets its messages go and may take one up at any moment, so
        // a message is claimed before it is begun by any copy but the first to hear of it in line.
        // One left open elsewhere too: its own machine may be coming back this moment.
        let claims = left && away.is_some()
            || sense.is_some()
                && (look || asks != Asks::First)
                && alone.is_none()
                && state.peers.values().any(|p| p.alive(now))
                && !state.has_claimed(chat);
        if claims {
            if !state.claim(key, chat, now) {
                drop(state);
                self.kick();
                return None;
            }
            state.claimed.insert(key.into());
        } else if look && asks != Asks::Now && state.read_ms < first + ahead * TURN_TO_ACT {
            drop(state);
            self.kick();
            return Some(Say::Wait);
        }
        state.asked.remove(key);
        state.claims.remove(key);
        state.acting.insert(key.into(), (chat.into(), now));
        let State {
            claimed, acting, ..
        } = &mut *state;
        claimed.retain(|key| acting.contains_key(key));
        Self::remember_takeover(&mut state, key, chat, now);
        drop(state);
        self.kick();
        Some(Say::Act)
    }

    /// Takes back what this copy asked for, so the others needn't wait for it.
    fn unclaim(&self, state: &mut State, key: &str) {
        if state.claims.remove(key).is_some() {
            self.kick();
        }
    }

    /// The due tasks to leave for now, asked before each run: all but the first that is this
    /// copy's to run. Those in `held` wait here, so none of them is that one: another copy can run
    /// it, and what comes after it goes on.
    pub fn tasks_to_leave(&self, held: &[String]) -> ouro_arc::Result<Vec<String>> {
        self.tasks_to_leave_where(|task| held.contains(&task.id))
    }

    pub(super) fn tasks_to_leave_where(
        &self,
        held: impl Fn(&ScheduledTask) -> bool,
    ) -> ouro_arc::Result<Vec<String>> {
        let mut leave = Vec::new();
        let holding = self.store.held_reminders()?;
        let now = self.clock.now_ms();
        let (alone, no_takeover_evidence) = {
            let state = lock(&self.state);
            let none_handed = holding.is_empty()
                && state
                    .peers
                    .values()
                    .all(|p| p.note.handed.is_empty() && p.note.holding.is_empty());
            (
                none_handed && state.alone(now) && state.unread.is_empty(),
                state.peers.is_empty() && state.takeovers.is_empty(),
            )
        };
        if alone && no_takeover_evidence {
            return Ok(leave);
        }
        let mut on = None;
        let mut running = Vec::new();
        let mut pending = Vec::new();
        for task in self.store.list_scheduled_tasks()? {
            if let Some(at) = task.next_run_ms.filter(|_| task.status == "running") {
                running.push(task_run(&task.id, at));
                continue;
            }
            let due = task.next_run_ms.filter(|at| *at <= now);
            let Some(due) = due.filter(|_| task.enabled && task.status == "active") else {
                continue;
            };
            if task.id.starts_with(ouro_arc::UNANSWERED_WAKE) {
                continue;
            }
            let key = task_run(&task.id, due);
            let chat = format!("scheduled:{}", task.id);
            if alone || crate::heart::hand_off::stays(&self.store, &task)? {
                Self::remember_takeover(&mut lock(&self.state), &key, &chat, now);
                pending.push(key);
                continue;
            }
            let home = task.machine_id.as_deref();
            if held(&task)
                || holding.contains_key(&key)
                || on.is_some()
                || self.turn_of(&key, &chat, None, home, Asks::First) == Some(Say::Wait)
            {
                leave.push(task.id);
            } else {
                on = Some(key);
            }
        }
        // One this copy was to run and that is no longer due. Those it has claimed stay: their
        // turns may not be in the store yet, and until then nothing else tells the others.
        let mut state = lock(&self.state);
        state.acting.retain(|key, _| {
            !key.starts_with("scheduled:") || on.as_ref() == Some(key) || running.contains(key)
        });
        pending.extend(running);
        Self::forget_unstarted_takeovers(&mut state, &pending);
        Ok(leave)
    }

    /// The due work of other machines that waits because this copy can't hear them, each as
    /// `{what, title, home, why}` for doctor.
    pub fn waiting(&self) -> ouro_arc::Result<Vec<Value>> {
        let now = self.clock.now_ms();
        let why = |home: &str| lock(&self.state).cant_hear(home, now);
        {
            // Mostly it hears them all, and then this reads nothing from the store.
            let state = lock(&self.state);
            let settling = state.read_ms == 0 && now < state.settle_until;
            if settling || state.hears_all(now) {
                return Ok(Vec::new());
            }
        }
        // Another machine's, while this copy can't hear it.
        let elsewhere = |home: Option<&str>| {
            let home = home.filter(|h| !is_home(h, &self.place.machine, &self.place.name))?;
            Some((home.to_string(), why(home)?))
        };
        let mut waits = Vec::new();
        for task in self.store.list_scheduled_tasks()? {
            let on = task.enabled && task.status == "active";
            if on
                && task.next_run_ms.is_some_and(|at| at <= now)
                && !crate::heart::hand_off::stays(&self.store, &task)?
            {
                let from = elsewhere(task.machine_id.as_deref());
                waits.extend(from.map(|(home, why)| ("task", task.title, home, why)));
            }
        }
        for rec in self.store.list(ouro_arc::KIND_HABITS)? {
            let home = rec.body["frontmatter"]["machine"].as_str();
            let Some((home, why)) = elsewhere(home) else {
                continue;
            };
            let next = self.store.habit_due(&rec, now).next_ms;
            if next.is_some_and(|at| at <= now) {
                waits.push(("habit", rec.id, home, why));
            }
        }
        let waits = waits.into_iter();
        let waits = waits.map(|(what, title, home, why)| {
            json!({"what": what, "title": title, "home": home, "why": why})
        });
        Ok(waits.collect())
    }

    /// Publishes and reads until stopped, then says goodbye.
    fn run(&self) {
        // The last round that is over.
        let over = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let mut round = 0;
            while !self.stop.load(Ordering::SeqCst) {
                round += 1;
                let (began, over) = (Instant::now(), &over);
                let beat = move || {
                    self.beat();
                    over.fetch_max(round, Ordering::SeqCst);
                    let _kicked = lock(&self.kicked.0);
                    self.kicked.1.notify_all();
                };
                let name = std::thread::Builder::new().name("ouro-beat".into());
                if name.spawn_scoped(s, beat).is_err() {
                    beat();
                }
                self.wait_for_next(began, || over.load(Ordering::SeqCst) == round);
            }
        });
        let reached = {
            let state = lock(&self.state);
            state.noted_ms != 0 && state.blind_since.is_none()
        };
        if reached {
            self.stop.store(false, Ordering::SeqCst);
            // Kept first, in case it is killed once the others have heard.
            self.up(true);
            let _ = self.publish(true);
        }
        self.up(reached);
    }

    /// Waits until the round after the one that began at `began` is to begin. It doesn't wait for a
    /// slow one to be over, or one that hangs would leave this copy unheard for as long. However many
    /// messages come, slow rounds begin no closer together than slow git was ended.
    fn wait_for_next(&self, began: Instant, is_over: impl Fn() -> bool) {
        loop {
            let every = Duration::from_millis(if self.alone() { LONE_LOOK } else { BEAT });
            let mut kicked = lock(&self.kicked.0);
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let wait = match *kicked {
                true if is_over() => Duration::ZERO,
                true => self.git_limit.min(every),
                false => every,
            };
            let left = wait.saturating_sub(began.elapsed());
            if left.is_zero() {
                *kicked = false;
                return;
            }
            drop(self.kicked.1.wait_timeout(kicked, left));
        }
    }

    /// One round. This copy speaks before it listens, so of two copies that start together at
    /// least one hears the other.
    pub fn beat(&self) {
        self.up(false);
        let first = {
            let state = lock(&self.state);
            let first = state.noted_ms == 0;
            if first && state.asks_vault {
                // Another round does, and goes on with the key it gets.
                return;
            }
            first
        };
        if first {
            if !self.first_read(self.remote_limit) {
                return;
            }
            self.recall_working(false);
        } else {
            let _ = self.have_key();
        }
        // The vault can take most of what counts as being away.
        self.up(false);
        let here = (self.here)();
        let working = self.see_working(&here, self.clock.now_ms());
        let connected = here.senses;
        let (noted, news) = {
            let state = lock(&self.state);
            let more = connected.iter().any(|s| !state.told_ms.contains_key(s));
            // This machine may go without a last word, and a move then needs to know of it.
            let new = working.keys().any(|key| !state.told_worked.contains(key));
            // Doctor reads the note, so someone moving the bot sees each step a beat or two after
            // the look that found it.
            let same = match (&here.teams, &state.told_teams) {
                (Some(now), Some(told)) => now.says_the_same(told),
                (now, told) => now.is_none() && told.is_none(),
            };
            (state.noted_ms, more || new || !same)
        };
        let due = self.clock.now_ms().saturating_sub(noted) >= LONE_NOTE;
        // Also with no other copy up: one that starts once this machine has gone needs it then.
        let chat_news = self.chat_news.swap(false, Ordering::SeqCst) || self.cards_news();
        let alone = self.alone();
        if first || news || due || chat_news || !alone {
            if self.speak_and_listen(&connected).is_err() && chat_news {
                self.chat_news.store(true, Ordering::SeqCst);
            }
        } else {
            let _ = self.read(&connected, self.remote_limit);
        }
        self.take_up_left();
        if alone && !self.alone() {
            // Company, new or back: it must hear what happened before it starts to act.
            let _ = self.publish_round();
        }
        self.up(false);
    }

    /// Publishes, then reads. While the note is slow to go out, the read goes on beside it, or the
    /// others would go unheard; what the note told them then takes another read after it.
    fn speak_and_listen(&self, connected: &[String]) -> Result<bool, String> {
        let publish = || self.publish_round();
        let listen = || {
            let _ = self.read(connected, self.remote_limit);
        };
        std::thread::scope(|s| {
            let (out, is_out) = std::sync::mpsc::channel();
            let speak = move || {
                let said = publish();
                let _ = out.send(());
                said
            };
            let name = std::thread::Builder::new().name("ouro-note".into());
            let Ok(speaks) = name.spawn_scoped(s, speak) else {
                let said = publish();
                listen();
                return said;
            };
            let slow = is_out.recv_timeout(HEAD_START) == Err(RecvTimeoutError::Timeout);
            let beside = slow && {
                let name = std::thread::Builder::new().name("ouro-read".into());
                name.spawn_scoped(s, listen).is_ok()
            };
            let said = speaks
                .join()
                .unwrap_or_else(|_| Err("the note's thread ended early".into()));
            if !beside || said == Ok(true) {
                listen();
            }
            said
        })
    }

    /// Whether this machine was here before shows only until its first note.
    /// Even without a key, read so Doctor can say another copy is there.
    fn first_read(&self, limit: Duration) -> bool {
        let ready = self.open().and_then(|()| self.have_key()).is_ok();
        // Never replace the only surviving note of a rebuilt machine before reading it.
        self.read(&[], limit).is_ok() && ready
    }

    /// Runs the beats on a thread of their own until the handle is dropped.
    pub fn start(self: &Arc<Self>) -> Beating {
        let (copies, calls) = (Arc::clone(self), Arc::clone(self));
        let texts = Arc::clone(self);
        Beating {
            texts: std::thread::Builder::new()
                .name("ouro-texts".into())
                .spawn(move || texts.keep_timing_texts())
                .ok(),
            calls: std::thread::Builder::new()
                .name("ouro-calls".into())
                .spawn(move || calls.look_for_calls())
                .ok(),
            thread: std::thread::Builder::new()
                .name("ouro-copies".into())
                .spawn(move || copies.run())
                .ok(),
            copies: Arc::clone(self),
            teams: None,
        }
    }
}

/// Has the agent's copies on other machines and this one know of each other, when its bundle is
/// synced.
pub fn meet(daemon: &Arc<Daemon>, host: Option<&Arc<Host>>) -> Option<Beating> {
    let place = Place::of(daemon.bundle().root())?;
    // What the other copies say they finished is over here from the first look at their notes.
    daemon.note_cut_off();
    let senses: Vec<String> = daemon.bundle().agent.senses.keys().cloned().collect();
    let (asked, connected) = (Arc::downgrade(daemon), host.map(Arc::downgrade));
    let bundle = daemon.bundle().root().to_path_buf();
    let log: Arc<dyn TelemetrySink> =
        Arc::new(EchoSink::stderr(daemon.telemetry_sink(), Level::Warn));
    let has_teams = daemon.bundle().agent.senses.get("teams");
    let teams = has_teams.is_some_and(|s| s.enabled).then(|| {
        let (machine, name, clock) = (&place.machine, &place.name, daemon.clock());
        let host = connected.clone();
        let refused = move || {
            let host = host.as_ref().and_then(std::sync::Weak::upgrade);
            host.is_some_and(|h| h.model_refused())
        };
        let (log, refused) = (Arc::clone(&log), Box::new(refused));
        teams_endpoint::Endpoint::on_machine(&bundle, machine, name, clock, log, refused)
    });
    let says = teams.clone();
    let copies = Arc::new(Copies::new(
        place,
        daemon.arc_store().ok()?,
        daemon.clock(),
        Box::new(move || {
            let host = connected.as_ref().and_then(std::sync::Weak::upgrade);
            let Some(daemon) = asked.upgrade() else {
                return Here::default();
            };
            let mut here = Here::of(&daemon, host.as_deref());
            here.teams = says.as_ref().and_then(|t| t.word());
            here.senses.clone_from(&senses);
            here.senses
                .retain(|s| host.as_ref().is_some_and(|h| h.is_connected(s)));
            for (session, _) in here.sessions.values_mut() {
                *session = canonical_session(&bundle, session).into_owned();
            }
            here
        }),
        log,
    ));
    daemon.set_copies(Arc::clone(&copies));
    copies.make_calls_with(daemon);
    // Recovery and the monitor scan start before the first background beat can
    // finish. A returning copy with work to resume must listen first, even when
    // it was alone last time. An unreachable remote does not bar local work.
    let returning = match copies.store.machine_work() {
        Ok(work) => work.contains_key(&copies.place.machine),
        Err(error) => {
            copies.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "return_check_failed",
                    Level::Error,
                    copies.clock.now_ms(),
                )
                .attr("error", error.to_string()),
            );
            true
        }
    };
    if returning {
        copies.first_read(copies.git_limit);
    }
    if let Some(host) = host {
        host.set_copies(copies.clone());
        let host = Arc::downgrade(host);
        copies.finish_through(move || host.upgrade().map(|h| (*h).clone()));
    }
    let mut beating = copies.start();
    beating.teams = teams.map(|t| t.watch(Arc::downgrade(&copies)));
    Some(beating)
}

/// Leaves word for the other machines that the agent stopped here, once its daemon's process is
/// gone: one that a signal ended left none, and they would wait for it as for one that went quiet.
/// `gone` says whether it still is, and is asked again just before the word goes out. Whether that
/// word is on the remote now, from here or from the daemon itself; `false` when this machine never
/// left a note there or the agent runs again.
pub fn say_stopped(daemon: &Daemon, gone: &dyn Fn() -> bool) -> Result<bool, String> {
    let Some(place) = Place::of(daemon.bundle().root()) else {
        return Ok(false);
    };
    if !place.repo().join("HEAD").exists() || !gone() {
        return Ok(false);
    }
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    say_stopped_from(place, store, daemon.clock(), gone)
}

/// [`say_stopped`] for a place given by hand, as a test makes one.
pub fn say_stopped_from(
    place: Place,
    store: ArcStore,
    clock: Arc<dyn Clock>,
    gone: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let log = Arc::new(ouro_core::telemetry::NullSink);
    let copies = Copies::new(place, store, clock, Box::new(Here::default), log);
    // Word goes out also when no other machine is known: the agent may be moving to its first.
    copies.read(&[], copies.git_limit)?;
    let looked = copies.look_first(NoteFor::Goodbye);
    let git = lock(&copies.git);
    let now = copies.clock.now_ms();
    let (notes, unread) =
        read_notes(&copies.place).ok_or("the machines' notes can't be listed here")?;
    let mine = &copies.place.machine;
    if unread.iter().any(|(m, _)| m == mine) {
        return Err("state/copies.key can't read this machine's own note".into());
    }
    let Some(last) = notes.into_iter().find(|n| n.machine == *mine) else {
        return Ok(false);
    };
    if last.stopped {
        return Ok(true);
    }
    // Its work as the store has it now, or another machine would do again what ended since the
    // last note. What only the daemon that ran could tell is as it last said.
    let note = Note {
        cards_untold: copies.cards_untold(last.conversation.as_deref()),
        conversation: last.conversation,
        senses: last.senses,
        teams: last.teams,
        unfinished: last.unfinished,
        finished: last.finished,
        asking: last.asking,
        serves: last.serves,
        on_cards: last.on_cards,
        addresses: last.addresses,
        shown: last.shown,
        answers: last.answers,
        watches: last.watches,
        takes_calls: last.takes_calls,
        takes_files: last.takes_files,
        takes_phone_calls: last.takes_phone_calls,
        takes_session_calls: last.takes_session_calls,
        takes_texts: last.takes_texts,
        lately: last.lately,
        ..copies.note(now, true)?
    };
    if !gone() {
        return Ok(false);
    }
    let note = copies.make_ready(note, now, Vec::new(), &looked?)?;
    drop(git);
    // As [`Copies::run`] does at its end, or the agent would start here again as one that the others
    // never heard stop.
    copies.up(true);
    copies.send(note, remote::Time::new(copies.git_limit, copies.git_limit))?;
    copies.up(true);
    Ok(true)
}

/// The running beats; dropping it stops them after a last note.
pub struct Beating {
    copies: Arc<Copies>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Sends for the other machines.
    calls: Option<std::thread::JoinHandle<()>>,
    /// Times the texts that show up here.
    texts: Option<std::thread::JoinHandle<()>>,
    /// Who takes Teams; stopped with the beats.
    teams: Option<teams_endpoint::Watching>,
}

impl Drop for Beating {
    fn drop(&mut self) {
        // Its last word goes out with the stopped note, not after it.
        drop(self.teams.take());
        self.copies.stop_calls();
        self.copies.stop.store(true, Ordering::SeqCst);
        self.copies.kick();
        for thread in [self.calls.take(), self.texts.take(), self.thread.take()]
            .into_iter()
            .flatten()
        {
            let _ = thread.join();
        }
    }
}

impl OtherCopies for Copies {
    fn refuses(&self, sense: &str) -> Option<Refusal> {
        self.refusal(sense)
    }

    fn alone(&self) -> bool {
        lock(&self.state).alone(self.clock.now_ms())
    }

    fn connected(&self) {
        self.kick();
    }

    fn chat_changed(&self) {
        self.chat_news.store(true, Ordering::SeqCst);
        self.kick();
    }

    fn alone_for(&self, sense: &str) -> bool {
        let state = lock(&self.state);
        let now = self.clock.now_ms();
        state.alone(now) && !state.absences.contains_key(sense)
    }

    fn no_other_hears(&self, sense: &str, since_ms: u64) -> bool {
        let state = lock(&self.state);
        // One that connects it stops waiting with a read from when nobody can go by its old note
        // any more, and that read has to show what came here.
        let noted = state.noted_ms >= since_ms;
        noted
            && state.alone_hears(sense, self.clock.now_ms())
            && state.told_and_read(sense, since_ms)
    }

    fn done(&self, key: &str) -> bool {
        let state = lock(&self.state);
        let message = answers(key);
        state.left_is_answered(message)
            || !state.is_left(message) && state.any_says(key, |note, t| state.is_done(note, t))
    }

    fn is_up(&self, machine: &str, sense: &str) -> bool {
        let (now, state) = (self.clock.now_ms(), lock(&self.state));
        let mut peers = state.peers.values();
        peers.any(|p| p.note.machine == machine && p.alive(now) && p.has_sense(sense))
    }

    fn given(&self, key: &str) -> Say {
        let state = lock(&self.state);
        let now = self.clock.now_ms();
        let message = answers(key);
        let given = match state.is_left(message) || state.is_finished(message) {
            true => state.left_is_answered(message),
            false => state.any_says(key, |_, t| t.went_out == Some(true)),
        };
        if given {
            Say::Done
        } else if state.unsure(now) || state.is_on_left(message, now) {
            Say::Wait
        } else {
            Say::Act
        }
    }

    fn say(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Say {
        self.turn_of(key, chat, Some(sense), home, Asks::First)
            .unwrap_or(Say::Wait)
    }

    fn say_again(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Say {
        self.turn_of(key, chat, Some(sense), home, Asks::Again)
            .unwrap_or(Say::Wait)
    }

    fn take(&self, key: &str, chat: &str, sense: &str, home: Option<&str>) -> Option<Say> {
        self.turn_of(key, chat, Some(sense), home, Asks::Now)
    }

    fn let_go(&self, key: &str) {
        let mut state = lock(&self.state);
        let was_on = state.acting.remove(key).is_some();
        self.unclaim(&mut state, key);
        if was_on {
            self.kick();
        }
    }

    fn line(&self, key: &str, handed_ms: u64) -> Say {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        if state.any_says(key, |note, t| {
            state.is_done(note, t) || t.went_out == Some(true)
        }) {
            return Say::Done;
        }
        // A copy that starts acts after `SETTLE` at the soonest, so another can have said a line
        // only if this one restarted, or read no notes for that long, since it was handed over.
        let old = handed_ms < self.started_ms || now.saturating_sub(handed_ms) >= SETTLE;
        let stale = now.saturating_sub(state.read_ms) >= SETTLE
            && (state.slow_since).is_none_or(|since| now.saturating_sub(since) < SETTLE);
        if !old || now >= state.settle_until && !stale {
            return Say::Act;
        }
        drop(state);
        self.kick();
        Say::Wait
    }

    fn tell(&self) {
        self.tell_now();
    }

    fn told_since(&self, ms: u64) -> bool {
        let state = lock(&self.state);
        // Told, and the others heard after that.
        state.heard_noted > ms || !state.peers.values().any(|p| p.alive(self.clock.now_ms()))
    }

    fn still_mine(&self, key: &str, taken: bool) -> Say {
        self.left_to_me(key, taken)
    }

    fn noted_lately(&self) -> bool {
        let (now, state) = (self.clock.now_ms(), lock(&self.state));
        now.saturating_sub(state.out_ms) < 2 * BEAT || !state.peers.values().any(|p| p.alive(now))
    }

    fn nobody_on(&self, key: &str, since_ms: u64) -> bool {
        let now = self.clock.now_ms();
        let state = lock(&self.state);
        let mut others = state.peers.values().filter(|p| p.alive(now));
        others.all(|p| {
            p.moved_ms >= since_ms + BEAT && !p.trails.keys().any(|on| answers(on) == answers(key))
        })
    }
}

/// What doctor knows of the agent's copies: the list of them from their notes when its bundle
/// syncs, or `{"off": <why>}` when no other copy could hear of this one ([`Place::find`]).
/// [`health`] judges it.
pub fn report(bundle: &Path, now: u64) -> Value {
    match Place::find(bundle) {
        Ok(place) => report_at(&place, now),
        Err(why) => json!({"off": why}),
    }
}

/// [`report`]'s list for a place given by hand, as a test or the simulator makes one. Empty when
/// this machine has never kept the notes, and `{"unread": <why>, "no_git": <bool>}` when they
/// can't be read from here.
pub fn report_at(place: &Place, now: u64) -> Value {
    let (mut notes, mut unread) = match kept_notes(place) {
        Ok(read) => read,
        Err(why) => return json!({"unread": why, "no_git": no_git()}),
    };
    unread.retain(|(m, at)| *m != place.machine && now.saturating_sub(*at) < FORGOTTEN);
    notes.retain(|n| n.machine == place.machine || now.saturating_sub(n.at_ms) < FORGOTTEN);
    let ago = |at: u64| now.saturating_sub(at) / 1000;
    let owners = channels::owners(place).unwrap_or_default();
    let mut copies: Vec<Value> = notes
        .iter()
        .map(|n| {
            let here = n.machine == place.machine;
            // One on its own writes seldom.
            let late = SILENT + if here { LONE_NOTE } else { 2 * MINUTE };
            let alive = !n.stopped && now.saturating_sub(n.at_ms) < late;
            // One that went down sooner may not have asked its person.
            let had_its_turn = |end: &EndTold| {
                alive || n.at_ms.saturating_sub(end.told_ms) >= peers::READ_EVERY.as_millis() as u64
            };
            json!({
                "machine": n.machine,
                "name": n.name,
                "host": Some(&n.host).filter(|h| !h.is_empty()),
                "here": here,
                "alive": alive,
                "stopped": n.stopped,
                "paused": n.paused,
                "people_senses": n.people_senses,
                "seen_s_ago": ago(n.at_ms),
                "clock_ahead": n.at_ms > now + CLOCK_SLACK,
                "acted_s_ago": n.acted_ms.map(ago),
                "senses": n.senses,
                "senses_worked": n.worked.iter().flat_map(BTreeMap::keys)
                    .filter_map(|key| key.strip_prefix(Kind::Sense.prefix()))
                    .collect::<Vec<_>>(),
                "channels": channels::of(&owners, &n.machine),
                "answers": n.answers,
                "given_up": n.given_up.iter().map(|g| {
                    json!({"what": g.what, "due": format_iso8601_utc(g.due_ms)})
                }).collect::<Vec<_>>(),
                "teams": n.teams,
                "ends_told": n.ends_told.iter().map(|end| json!({
                    "key": end.key, "ends_ms": end.ends_ms, "cut_off": !had_its_turn(end)
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    copies.extend(unread.iter().map(|(machine, at)| {
        json!({"machine": machine, "name": "another copy", "here": false, "unreadable": true,
            "seen_s_ago": ago(*at)})
    }));
    json!(copies)
}

/// Whether, by [`report`], this copy leaves the telling of a sign-in's end to another: one was told
/// it ([`peers::ELSEWHERE`]), or a live one is before this one in line for it ([`peers::HELD`]).
/// `left` is that this copy left it to one that was told before, which still holds when that one's
/// note is gone. One that went down soon after it was told may not have asked, so it doesn't count.
pub fn end_left_to_another(
    copies: &Value,
    key: &str,
    ends_ms: u64,
    left: bool,
) -> Option<&'static str> {
    let copies = copies.as_array().map_or(&[][..], Vec::as_slice);
    let (here, others): (Vec<&Value>, Vec<&Value>) =
        copies.iter().partition(|copy| copy["here"] == true);
    let mut told = others
        .iter()
        .filter_map(|copy| copy["ends_told"].as_array())
        .flatten()
        .filter(|end| {
            let same = |at| peers::same_end(at, ends_ms);
            end["key"] == key && end["ends_ms"].as_u64().is_some_and(same)
        })
        .map(|end| end["cut_off"] != true)
        .peekable();
    if (left && told.peek().is_none()) || told.any(|asked| asked) {
        return Some(peers::ELSEWHERE);
    }
    let place = |copy: &&Value| Some(place_in_line(copy["machine"].as_str()?, key));
    let own = here.first().and_then(place)?;
    let mut live = others.iter().filter(|copy| copy["alive"] == true);
    live.any(|copy| place(copy).is_some_and(|theirs| theirs < own))
        .then_some(peers::HELD)
}

/// What the agent's other machines had working when they last said, however long ago that was: a
/// machine that is gone for good still tells here what it could do.
pub fn had_elsewhere(bundle: &Path, now: u64) -> Elsewhere {
    match Place::find(bundle) {
        Ok(place) => had_elsewhere_at(&place, now),
        Err(why) => Elsewhere {
            off: Some(why.into()),
            ..Elsewhere::default()
        },
    }
}

/// [`had_elsewhere`] for a place given by hand, as [`report_at`].
pub fn had_elsewhere_at(place: &Place, now: u64) -> Elsewhere {
    let (mut notes, mut unread) = match kept_notes(place) {
        Ok(read) => read,
        Err(why) => {
            return Elsewhere {
                unread: Some(why),
                ..Elsewhere::default()
            };
        }
    };
    let mine = unread.iter().any(|(m, _)| *m == place.machine);
    unread.retain(|(m, _)| *m != place.machine);
    let own = notes.iter().position(|n| n.machine == place.machine);
    let own = own.map(|at| notes.remove(at));
    // It may have been another machine's, whose home folder this one is a copy of.
    let mine = mine || own.as_ref().is_some_and(|own| own.lost);
    let copied = own.and_then(|own| before(&own, &place.host));
    let mut others: Vec<(Before, bool)> = copied.into_iter().map(|b| (b, false)).collect();
    others.extend(notes.iter().map(|note| {
        let quiet = now.saturating_sub(note.at_ms) >= SILENT + 2 * MINUTE;
        (Before::from(note), !note.stopped && !quiet)
    }));
    others.sort_by_key(|(n, _)| std::cmp::Reverse(n.at_ms));
    let mut had: Vec<Had> = Vec::new();
    for (note, alive) in &others {
        for (key, &at) in &note.worked {
            let found = Kind::ALL.into_iter().find_map(|kind| {
                let name = key.strip_prefix(kind.prefix())?;
                Some((kind, name.to_string()))
            });
            // A newer build may name a kind this one doesn't know.
            let Some((kind, name)) = found else {
                continue;
            };
            let this = Had {
                kind,
                name,
                on: note.name.clone(),
                ago_ms: now.saturating_sub(at),
                alive: *alive && at >= note.at_ms,
            };
            let mut known = had.iter_mut();
            match known.find(|h| h.kind == this.kind && h.name == this.name) {
                // One that still does it says more than one that did it last and is gone.
                Some(known) if (!known.alive, known.ago_ms) <= (!this.alive, this.ago_ms) => {}
                Some(known) => *known = this,
                None => had.push(this),
            }
        }
    }
    let older = others.iter().filter(|(n, _)| n.older);
    let lost = others.iter().filter(|(n, _)| n.lost);
    Elsewhere {
        had,
        older: older.map(|(n, _)| n.name.clone()).collect(),
        lost: lost.map(|(n, _)| n.name.clone()).collect(),
        lost_here: mine,
        machines: others.iter().map(|(n, _)| n.name.clone()).collect(),
        unreadable: unread.len(),
        ..Elsewhere::default()
    }
}

/// The machines the agent in `bundle` is known to run on, by id and name, this one first, and why
/// the others' notes couldn't be read, when there may be more.
pub fn machines(bundle: &Path) -> (Vec<(String, String)>, Option<String>) {
    let Some(here) = ouro_core::turn::read_local_machine_id() else {
        return Default::default();
    };
    let name = ouro_core::turn::read_local_machine_name().unwrap_or_else(|| here.clone());
    let read = Place::of(bundle).map_or_else(|| Ok(Default::default()), |p| kept_notes(&p));
    let (notes, unread) = match read {
        Ok((notes, _)) => (notes, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    let others = notes.into_iter().filter(|n| n.machine != here);
    let mut all = vec![(here.clone(), name)];
    all.extend(others.map(|n| (n.machine, n.name)));
    (all, unread)
}

/// The name of the machine that `home` names by id or name, if one of `machines` is it.
pub fn home_name<'a>(home: &str, machines: &'a [(String, String)]) -> Option<&'a str> {
    let mut machines = machines.iter();
    machines
        .find(|(id, name)| is_home(home, id, name))
        .map(|(_, name)| name.as_str())
}

/// The notes kept here can't be read at all, so nothing is known of any copy.
pub const NOTES_UNREAD: &str = "notes_unread";
/// Another copy's note can't be read with this machine's key.
pub const COPY_UNREADABLE: &str = "copy_unreadable";
/// The other copies' notes can't be fetched from the bundle's remote.
pub const NOTES_OUT_OF_REACH: &str = "notes_out_of_reach";
/// No other copy can hear this one: it writes no note, or can't (see [`Health::off`]).
pub const COPY_NOT_HEARD: &str = "copy_not_heard";
/// Fewer than two copies are alive, so losing one machine leaves the agent dark.
pub const COPIES_TOO_FEW: &str = "copies_too_few";
/// The live copies can't be told to run on two machines, so losing one may leave it dark.
pub const COPIES_ONE_MACHINE: &str = "copies_one_machine";
/// Two machines are alive, but fewer than two can both answer people and start
/// the agent's own work.
pub const COPIES_NOT_READY: &str = "copies_not_ready";

/// Whether a live copy could take over, as far as its note says: answer people, and start the
/// agent's own work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// It still answers whoever writes, but its check-ins and reminders wait for the resume.
    Paused,
    NoSense,
    /// Teams is its only sense for people, and the bot points at another copy.
    Standby,
    /// Teams is its only sense for people, and it didn't say where the bot points.
    TeamsUnclear,
    /// Teams is its only sense for people, and what it says of the bot names a fault or doesn't
    /// show that messages reach it.
    TeamsUnproved,
    /// Its note doesn't say, as an older build's doesn't.
    Unknown,
    /// Its note is too old, or dated in the future.
    Stale,
}

/// Liveness has a grace period for a machine that writes seldom. Its last word about
/// being able to answer is only as good as a peer's word during a turn.
pub fn readiness(copy: &Value) -> Readiness {
    if copy["clock_ahead"] == true {
        return Readiness::Stale;
    }
    let Some(age) = copy["seen_s_ago"].as_u64() else {
        return Readiness::Unknown;
    };
    if copy["alive"] != true || age >= SILENT / 1000 {
        return Readiness::Stale;
    }
    match (copy["paused"].as_bool(), copy["people_senses"].as_array()) {
        (Some(true), _) => Readiness::Paused,
        (Some(false), Some(senses)) if senses.is_empty() => Readiness::NoSense,
        (Some(false), Some(senses)) if senses.iter().all(|s| s == "teams") => {
            by_teams(&copy["teams"])
        }
        (Some(false), Some(_)) => Readiness::Ready,
        _ => Readiness::Unknown,
    }
}

/// A linked sense-teams isn't enough to be reached: a bot has one address, on one machine.
fn by_teams(word: &Value) -> Readiness {
    match (word["verdict"]["kind"].as_str(), word["why"].as_str()) {
        (Some("here"), None) => Readiness::Ready,
        (Some("held" | "doubted" | "lost"), _) => Readiness::Standby,
        (None | Some("off" | "unreadable"), _) => Readiness::TeamsUnclear,
        _ => Readiness::TeamsUnproved,
    }
}

/// Whether the agent outlives the loss of any one machine, judged from [`report`] alone, so a
/// report fetched from another machine gets the same verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Health {
    /// The names of the copies alive now. Copies that share a machine id share one note, so
    /// they count once.
    pub live: Vec<String>,
    /// The machines those run on ([`host_id`]), each once.
    pub hosts: Vec<String>,
    /// How many distinct machines have a working sense for people ([`readiness`]). It is no part of `problem`.
    pub ready_hosts: usize,
    /// Live copies that don't say which machine they run on: none counts as a machine of its
    /// own.
    pub unplaced: Vec<String>,
    /// Why no other copy could hear of this one, when none could: [`SYNC_OFF`], [`NO_REMOTE`]
    /// or [`NO_MACHINE_ID`].
    pub off: Option<String>,
    /// What is wrong, the most pressing first: [`NOTES_UNREAD`], [`COPY_UNREADABLE`],
    /// [`COPY_NOT_HEARD`], [`COPIES_TOO_FEW`] or [`COPIES_ONE_MACHINE`]. `None` only for two live copies on two
    /// machines that say so.
    pub problem: Option<&'static str>,
}

pub fn health(copies: &Value) -> Health {
    if let Some(why) = copies["off"].as_str() {
        let problem = if why == SYNC_OFF {
            COPIES_TOO_FEW
        } else {
            COPY_NOT_HEARD
        };
        return Health {
            off: Some(why.into()),
            problem: Some(problem),
            ..Health::default()
        };
    }
    if copies["unread"].is_string() {
        return Health {
            problem: Some(NOTES_UNREAD),
            ..Health::default()
        };
    }
    let known = copies.as_array().map_or(&[][..], Vec::as_slice);
    let name = |c: &Value| c["name"].as_str().unwrap_or_default().to_string();
    let live: Vec<&Value> = known.iter().filter(|c| c["alive"] == true).collect();
    let host = |c: &Value| {
        c["host"]
            .as_str()
            .filter(|h| !h.is_empty())
            .map(str::to_string)
    };
    let mut hosts: Vec<String> = live.iter().filter_map(|c| host(c)).collect();
    hosts.sort();
    hosts.dedup();
    let ready_hosts = live
        .iter()
        .filter(|c| readiness(c) == Readiness::Ready)
        .filter_map(|c| host(c))
        .collect::<HashSet<_>>()
        .len();
    let unplaced = live.iter().filter(|c| host(c).is_none()).map(|c| name(c));
    let heard = live.iter().any(|c| c["here"] == true);
    let problem = if known.iter().any(|c| c["unreadable"] == true) {
        Some(COPY_UNREADABLE)
    } else if !heard {
        Some(COPY_NOT_HEARD)
    } else if live.len() < 2 {
        Some(COPIES_TOO_FEW)
    } else if hosts.len() < 2 {
        Some(COPIES_ONE_MACHINE)
    } else {
        None
    };
    Health {
        live: live.iter().map(|c| name(c)).collect(),
        hosts,
        ready_hosts,
        unplaced: unplaced.collect(),
        problem,
        ..Health::default()
    }
}

#[test]
fn a_daemon_paused_watch_is_held_in_both_remote_lists_until_it_resumes() {
    use crate::heart::schedule_tools::ScheduleTools;
    use crate::proprioception::{now_board::View, steering::Steering};
    use ouro_core::{ManualClock, ToolCall, ToolContext, ToolExecutor, Trust};
    use std::sync::OnceLock;

    let dir = tempfile::tempdir().unwrap();
    let now = 1_800_000_000_000;
    let clock = Arc::new(ManualClock::new(now));
    let copy = |name: &str| {
        let bundle = dir.path().join(name);
        let store = ArcStore::open_bundle(&bundle).unwrap();
        store.set_machine(name).unwrap();
        std::fs::write(
            bundle.join("agent.json"),
            json!({
                "name":"watcher",
                "outward":{"provider":"synthetic", "model":"synthetic-outward"},
                "inner":{"provider":"synthetic", "model":"synthetic-inner"},
                "senses":{"cli":{"enabled":true}},
            })
            .to_string(),
        )
        .unwrap();
        Arc::new(Copies::new(
            Place {
                bundle,
                machine: name.into(),
                name: name.into(),
                host: name.into(),
                remote: String::new(),
                vault: None,
            },
            store,
            clock.clone(),
            Box::new(Here::default),
            Arc::new(ouro_core::telemetry::NullSink),
        ))
    };
    let (peer, here, restored) = (copy("studio"), copy("here"), copy("restored"));
    let daemon = Arc::new(
        Daemon::open(&peer.place.bundle)
            .unwrap()
            .with_clock(clock.clone())
            .with_machine("studio"),
    );
    peer.make_calls_with(&daemon);
    let tools = |copy: &Arc<Copies>| {
        let slot = Arc::new(OnceLock::new());
        assert!(slot.set(copy.clone()).is_ok());
        ScheduleTools::new(Arc::new(copy.store.clone()), clock.clone())
            .with_bundle_root(copy.place.bundle.clone())
            .with_copies(slot)
            .with_jobs(Arc::new(ouro_hands::JobManager::new(
                Arc::new(copy.store.clone()),
                Arc::new(ouro_sandbox::Sandbox::detect()),
                copy.place.bundle.join("state/jobs"),
            )))
    };
    let call = |tools: &ScheduleTools, name: &str, input: Value| {
        let result = tools.execute(
            &ToolCall {
                id: "test".into(),
                name: name.into(),
                input,
            },
            &ToolContext {
                bundle_id: "watcher".into(),
                session_id: "cli".into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            },
        );
        assert!(!result.is_error, "{}", result.content);
        serde_json::from_str::<Value>(&result.content).unwrap()
    };
    let owner = tools(&peer);
    let made = call(
        &owner,
        "schedule_task",
        json!({
            "title":"Wait for the build", "prompt":"Read build/proof", "on_event":"ping"
        }),
    );
    let id = made["watch_id"].as_str().unwrap();
    for observer in [&here, &restored] {
        let card = observer.place.bundle.join("desk/build/proof");
        std::fs::create_dir_all(&card).unwrap();
        std::fs::write(card.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    }
    let task = peer.store.get_scheduled_task(id).unwrap().unwrap().body;
    restored
        .store
        .put_record(KIND_SCHEDULED_TASKS, id, &json!(task))
        .unwrap();
    let monitor = peer
        .store
        .get_record(ouro_arc::KIND_JOB_MONITORS, id)
        .unwrap()
        .unwrap();
    restored
        .store
        .put_record(ouro_arc::KIND_JOB_MONITORS, id, &monitor.body)
        .unwrap();
    let steering = Steering::new(Default::default(), Default::default());
    for (daemon_paused, watch_paused, status) in [
        (false, false, "watching"),
        (true, false, "held"),
        (true, true, "paused"),
        (false, true, "paused"),
        (false, false, "watching"),
    ] {
        peer.store
            .set_flag(crate::PAUSE_CONTROL_FLAG, daemon_paused, now)
            .unwrap();
        call(
            &owner,
            "tune_watch",
            json!({
                "id":id, "status":if watch_paused { "paused" } else { "watching" }
            }),
        );
        let before = peer
            .store
            .get_record(ouro_arc::KIND_JOB_MONITORS, id)
            .unwrap()
            .unwrap();
        for input in [json!({}), json!({"id":id})] {
            let list = call(&owner, "list_scheduled_tasks", input);
            assert_eq!(list["scheduled_tasks"][0]["status"], status, "{list}");
        }
        for observer in [&here, &restored] {
            let note = serde_json::from_value(json!(peer.note(now, false).unwrap())).unwrap();
            let mut state = lock(&observer.state);
            state.settle_until = now;
            state.read_ms = now;
            state
                .peers
                .insert("studio".into(), Peer::new(note, now, None));
            drop(state);
            let tools = tools(observer);
            let list = call(&tools, "list_scheduled_tasks", json!({}));
            let row = list["scheduled_tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == id)
                .unwrap();
            assert_eq!(row["status"], status, "{list}");
            if Arc::ptr_eq(observer, &restored) {
                let detail = call(&tools, "list_scheduled_tasks", json!({"id":id}));
                assert_eq!(detail["scheduled_tasks"][0]["status"], status, "{detail}");
            }
            let board = View {
                arc: &observer.store,
                bundle_root: &observer.place.bundle,
                steering: &steering,
                session: "cli:reader",
                friend_id: None,
                whole: true,
                shown: Default::default(),
                copies: Some(observer),
                hours: 3,
                no_calls: None,
            }
            .board(now, None)
            .render()
            .unwrap();
            assert_eq!(
                board.contains("1 idle cards ("),
                status != "watching",
                "{board}",
            );
            if status == "held" {
                assert!(board.contains("held;"), "{board}");
            }
            assert!(!observer.store.flag(crate::PAUSE_CONTROL_FLAG).unwrap());
        }
        let after = peer
            .store
            .get_record(ouro_arc::KIND_JOB_MONITORS, id)
            .unwrap()
            .unwrap();
        assert_eq!(
            (after.generation, after.body),
            (before.generation, before.body)
        );
    }
}

#[test]
fn a_peers_watch_covers_the_card_it_names_until_expiry_and_notes_from_older_copies_still_read() {
    use crate::proprioception::{now_board::View, steering::Steering};

    let dir = tempfile::tempdir().unwrap();
    let now = 1_797_777_000_000;
    let copy = |name: &str| {
        let bundle = dir.path().join(name);
        let store = ArcStore::open_bundle(&bundle).unwrap();
        std::fs::write(bundle.join("agent.json"), "{}").unwrap();
        let place = Place {
            bundle,
            machine: name.into(),
            name: name.into(),
            host: name.into(),
            remote: String::new(),
            vault: None,
        };
        Copies::new(
            place,
            store,
            Arc::new(ouro_core::ManualClock::new(now)),
            Box::new(Here::default),
            Arc::new(ouro_core::telemetry::NullSink),
        )
    };
    let (here, peer) = (copy("here"), copy("studio"));
    let prompt = "Print trips/boat\nPromise-Step: proof#2";
    let task = json!({"id":"print", "title":"Watch", "prompt":prompt, "schedule":"once",
        "enabled":true, "one_shot":true, "status":ouro_arc::TASK_WATCHING});
    // A pending restart can expire; an untold exit still wakes after expiry.
    let monitor = json!({"job_id":"j", "command":"wait", "cwd":"/", "wake_on":"exit",
        "expires_at_ms":now+1, "max_wakes":1, "resume_job":true});
    peer.store
        .put_record(KIND_SCHEDULED_TASKS, "print", &task)
        .unwrap();
    peer.store
        .put_record(ouro_arc::KIND_JOB_MONITORS, "print", &monitor)
        .unwrap();
    let hear = |note: Value| {
        let mut state = lock(&here.state);
        state.settle_until = now;
        state.read_ms = now;
        let note = serde_json::from_value(note).unwrap();
        state
            .peers
            .insert("studio".into(), Peer::new(note, now, None));
    };
    let steering = Steering::new(Default::default(), Default::default());
    let view = View {
        arc: &here.store,
        bundle_root: &here.place.bundle,
        steering: &steering,
        session: "cli:reader",
        friend_id: None,
        whole: true,
        shown: Default::default(),
        copies: Some(&here),
        hours: 3,
        no_calls: None,
    };
    let board = |at| view.board(at, None).render().unwrap_or_default();
    let idle = |at| board(at).contains(" idle cards (");
    let dir = here.place.bundle.join("desk/trips/boat");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    let mut note = serde_json::to_value(peer.note(now, false).unwrap()).unwrap();
    // An older copy also says which steps of an ask its watch has.
    note["watching"][0]["steps"] = json!(["proof#2"]);
    hear(note.clone());
    assert!(!idle(now));
    assert!(idle(now + 1), "{:#?}", view.board(now + 1, None));
    // A desk or card kept only on this machine still counts, whatever part of the watch names it
    // and though its own machine sent no cards.
    let covered = |watch: Value| {
        let mut note = note.clone();
        note["watching"] = json!([watch]);
        hear(note);
        !idle(now)
    };
    for (title, prompt, command, names_one) in [
        ("Follow trips/boat", "Call Sam", "wait", true),
        ("Watch", "Call Sam about trips/boat", "wait", true),
        ("Watch", "Call Sam", "cat desk/trips/boat/log", true),
        (
            "Watch",
            "Call Sam",
            "cat \"${D:-~/desk}/trips/boat/log\"",
            true,
        ),
        (
            "Watch",
            "Keep an eye on trips/boat… then rest",
            "wait",
            true,
        ),
        ("Watch", "看trips/boat的记录", "wait", true),
        ("Watch", "Call Sam", "sh /work/trips/boat.sh", false),
    ] {
        let restart = json!({"input":{"title":title, "prompt":prompt, "command":command}});
        let watch =
            json!({"id":"w", "what":"Call Sam", "cards":[], "standing":true, "restart":restart});
        assert_eq!(covered(watch), names_one, "{title}, {prompt}, {command}");
    }
    let old = |what: &str| covered(json!({"what":what, "cards":[], "standing":true}));
    assert!(old("Call Sam about trips/boat"));
    assert!(old("Call Sam about trips/boat, then …"));
    assert!(!old("Call Sam about trips/boat…"));
    let cut = format!("Call Sam about trips/boat{}", ouro_mind::now::CUT);
    assert!(!old(&cut));
    // The last wake can still be waiting for its starter to finish. A match
    // outlives the deadline for new matches, but an expiry notice isn't work.
    for reason in ["expired", "matched"] {
        let kind = ouro_arc::KIND_JOB_MONITORS;
        let mut row = peer.store.get_record(kind, "print").unwrap().unwrap();
        row.body["matched"] = json!([]);
        row.body["resume_job"] = json!(false);
        row.body["wakes"] = json!(1);
        row.body["wake"] = json!({"reason":reason,"at_ms":now,"last":true});
        peer.store
            .cas_update(kind, "print", row.generation, &row.body)
            .unwrap();
        hear(serde_json::to_value(peer.note(now, false).unwrap()).unwrap());
        assert_eq!(idle(now + 1), reason == "expired");
        let watch = here.watch("studio", "print", None);
        assert!(watch.waking);
        assert_eq!(watch.expires_at_ms, Some(now + 1));
    }
    // One that was working on a wake when its machine went quiet still ends at its expiry.
    lock(&here.state).peers.get_mut("studio").unwrap().moved_ms = 0;
    assert!(!here.watch("studio", "print", None).waking);
    peer.store
        .set_flag(crate::PAUSE_CONTROL_FLAG, true, now)
        .unwrap();
    let note = peer.note(now, false).unwrap();
    assert!(note.watching.iter().all(|w| w.held && w.id == "print"));
    hear(serde_json::to_value(note).unwrap());
    assert!(idle(now));
}

#[test]
fn actual_running_habits_outlive_the_note_journal_and_include_manual_tools() {
    use ouro_core::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
    use std::sync::mpsc;

    struct Held {
        started: mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *lock(&self.0.0) = true;
            self.0.1.notify_all();
        }
    }
    impl ModelExecutor for Held {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let user = request
                .messages
                .iter()
                .rev()
                .find(|m| m.role == ouro_core::Role::User);
            let text = user.map(|m| m.text()).unwrap_or_default();
            let evidence = user
                .and_then(ouro_mind::prompt::turn_context_of)
                .unwrap_or_default();
            let asked = text.strip_prefix(evidence).unwrap_or(&text);
            if !asked.starts_with("/tool") && asked.contains("Check the synthetic pulse.") {
                self.started.send(()).unwrap();
                let _guard = self
                    .release
                    .1
                    .wait_while(lock(&self.release.0), |released| !*released)
                    .unwrap();
            }
            crate::SyntheticModel.complete(request, cancel)
        }
    }

    for manual in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        std::fs::write(root.join("agent.json"), r#"{"name":"companion","outward":{"provider":"synthetic","model":"synthetic-1"},"inner":{"provider":"synthetic","model":"synthetic-1"}}"#).unwrap();
        std::fs::write(
            root.join("habits/heartbeat.md"),
            "---\ncadence: 30m\nlastRun: 2026-12-10T08:00:00Z\n---\nCheck the synthetic pulse.\n",
        )
        .unwrap();
        let now = ouro_arc::parse_iso8601_utc_ms("2026-12-10T09:30:00Z").unwrap();
        let clock = Arc::new(ouro_core::ManualClock::new(now));
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
        let weak = Arc::downgrade(&daemon);
        let copies = Copies::new(
            Place {
                bundle: root.clone(),
                machine: "other".into(),
                name: "other".into(),
                host: "other".into(),
                remote: String::new(),
                vault: None,
            },
            daemon.arc_store().unwrap(),
            clock.clone(),
            Box::new(move || Here::of(&weak.upgrade().unwrap(), None)),
            Arc::new(ouro_core::telemetry::NullSink),
        );
        assert_eq!(
            copies.note(now, false).unwrap().running_habits,
            Some(Vec::new())
        );
        let (started, arrived) = mpsc::channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let model = Arc::new(Held {
            started,
            release: release.clone(),
        });
        daemon.set_model(model.clone());
        let running = daemon.clone();
        std::thread::scope(|threads| {
            let turn = threads.spawn(move || {
                if manual {
                    let mut req =
                        crate::TurnRequest::new("cli", r#"/tool run_habit_now {"id":"heartbeat"}"#);
                    req.trust = ouro_core::Trust::Family;
                    running.run_turn_arc(&req, model).unwrap();
                } else {
                    crate::BackgroundScheduler::new(
                        running,
                        model,
                        crate::SchedulerConfig::default(),
                    )
                    .tick();
                }
            });
            let release_on_exit = Release(release);
            let began = arrived.recv_timeout(Duration::from_secs(20));
            if began.is_ok() && !manual {
                for n in 0..=NOTE_TURNS {
                    clock.advance(1);
                    let req = crate::TurnRequest::new(&format!("chat-{n}"), "Hello.");
                    daemon
                        .run_turn_arc(&req, Arc::new(crate::SyntheticModel))
                        .unwrap();
                }
            }
            let note = copies.note(clock.now_ms(), false).unwrap();
            drop(release_on_exit);
            turn.join().unwrap();
            assert!(began.is_ok(), "{began:?}");
            assert!(
                !note
                    .turns
                    .iter()
                    .any(|t| t.chat == "habit:heartbeat" && t.key != t.chat),
                "fixture must exercise execution absent from the journal"
            );
            assert_eq!(note.running_habits, Some(vec!["heartbeat".into()]));
            assert_eq!(
                copies.note(clock.now_ms(), false).unwrap().running_habits,
                Some(Vec::new())
            );
            let observer = Copies::new(
                Place {
                    bundle: root,
                    machine: "here".into(),
                    name: "here".into(),
                    host: "here".into(),
                    remote: String::new(),
                    vault: None,
                },
                daemon.arc_store().unwrap(),
                clock.clone(),
                Box::new(Here::default),
                Arc::new(ouro_core::telemetry::NullSink),
            );
            {
                let mut state = lock(&observer.state);
                state.read_ms = clock.now_ms();
                state
                    .peers
                    .insert("other".into(), Peer::new(note, clock.now_ms(), None));
            }
            assert_eq!(observer.running_habits(), ["heartbeat"]);
            let note = copies.note(clock.now_ms(), false).unwrap();
            lock(&observer.state)
                .peers
                .insert("other".into(), Peer::new(note, clock.now_ms(), None));
            assert!(observer.running_habits().is_empty());
        });
    }
}

#[test]
fn doctor_exempts_only_habits_reported_running_in_fresh_live_copy_notes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("companion.ouro");
    std::fs::create_dir_all(root.join("habits")).unwrap();
    std::fs::write(root.join("agent.json"), r#"{"name":"companion","outward":{"provider":"synthetic","model":"synthetic-1"},"inner":{"provider":"synthetic","model":"synthetic-1"}}"#).unwrap();
    std::fs::write(
        root.join("habits/heartbeat.md"),
        "---\ncadence: 30m\nlastRun: 2026-12-10T08:00:00Z\n---\nBeat.\n",
    )
    .unwrap();
    let now = ouro_arc::parse_iso8601_utc_ms("2026-12-10T09:30:00Z").unwrap();
    let clock = Arc::new(ouro_core::ManualClock::new(now));
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let copies = Arc::new(Copies::new(
        Place {
            bundle: root.clone(),
            machine: "here".into(),
            name: "here".into(),
            host: "here".into(),
            remote: String::new(),
            vault: None,
        },
        daemon.arc_store().unwrap(),
        clock.clone(),
        Box::new(Here::default),
        Arc::new(ouro_core::telemetry::NullSink),
    ));
    daemon.set_copies(Arc::clone(&copies));
    let note = |stopped, turn_state: &str| {
        serde_json::from_value::<Note>(json!({
                "machine":"other", "name":"other", "at_ms":now, "stopped":stopped,
                "turns":[{"key":"habit:heartbeat:1","chat":"habit:heartbeat","started_ms":now-60*MINUTE,"state":turn_state}]
            })).unwrap()
    };
    let hear = |note| {
        let mut state = lock(&copies.state);
        state.read_ms = clock.now_ms();
        state
            .peers
            .insert("other".into(), Peer::new(note, clock.now_ms(), None));
    };
    let late = || {
        daemon.doctor()["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "habit_late")
    };
    assert!(late());
    let mut company = note(false, "done");
    company.turns.clear();
    hear(company.clone());
    let live = daemon.status().unwrap();
    // Due at 08:30. Two looks 30 s apart, the other copy's 45 s and two beats: 165 s.
    for (after_ms, expected) in [(165_000, false), (165_001, true)] {
        let at = now - 60 * MINUTE + after_ms;
        let other = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ouro_core::ManualClock::new(at)));
        let report = other.doctor_with_status(Some(&live));
        let named =
            (report["diagnostics"].as_array().unwrap().iter()).any(|d| d["code"] == "habit_late");
        assert_eq!(named, expected, "{after_ms}: {report}");
    }
    company.stopped = true;
    hear(company);
    let take = daemon.status().unwrap()["habit_copies_take_ms"].clone();
    assert_eq!(take, SILENT, "it may only be starting again");
    hear(note(false, "running"));
    assert!(!late(), "another copy is running the heartbeat");
    let mut explicit = note(false, "running");
    explicit.running_habits = Some(Vec::new());
    hear(explicit);
    assert!(late(), "a new empty list supersedes old journal entries");
    let mut explicit = note(false, "done");
    explicit.turns.clear();
    explicit.running_habits = Some(vec!["heartbeat".into()]);
    hear(explicit.clone());
    assert!(!late(), "execution need not appear in the bounded journal");
    explicit.stopped = true;
    hear(explicit.clone());
    assert!(late(), "a stopped copy's explicit list proves no run");
    explicit.stopped = false;
    hear(explicit);
    clock.advance(SILENT);
    assert!(late(), "a stale explicit list proves no run");
    let mut ownership = note(false, "running");
    ownership.turns[0].key = "habit:heartbeat".into();
    hear(ownership);
    assert!(
        late(),
        "ownership held through a followup is not an executing heartbeat"
    );
    hear(note(false, "done"));
    assert!(
        late(),
        "a finished turn without a current receipt is not a running turn"
    );
    hear(note(true, "running"));
    assert!(late(), "a stopped copy's old note proves no run");
    hear(note(false, "running"));
    clock.advance(SILENT);
    assert!(late(), "a stale note proves no run");
    std::fs::write(
        root.join("habits/heartbeat.md"),
        "---\ncadence: 30m\nmachine: other\nlastRun: 2026-12-10T08:00:00Z\n---\nBeat.\n",
    )
    .unwrap();
    let mut idle_home = note(false, "done");
    idle_home.turns.clear();
    idle_home.at_ms = clock.now_ms();
    hear(idle_home);
    let report = crate::BackgroundScheduler::new(
        daemon.clone(),
        Arc::new(crate::SyntheticModel),
        crate::SchedulerConfig::default(),
    )
    .tick();
    assert!(report.habits_ran.is_empty(), "{report:?}");
    let live = daemon.status().unwrap();
    let other = Daemon::open(&root).unwrap().with_clock(clock.clone());
    for report in [daemon.doctor(), other.doctor_with_status(Some(&live))] {
        let fault = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "habit_late")
            .unwrap();
        let says = fault["message"].as_str().unwrap();
        assert!(
            says.contains("home machine `other`") && !says.contains("scheduler dispatch"),
            "{report}"
        );
        assert_eq!(
            fault["severity"], "error",
            "it is there and hasn't started it"
        );
    }
    clock.advance(SILENT);
    let live = daemon.status().unwrap();
    for report in [daemon.doctor(), other.doctor_with_status(Some(&live))] {
        let all = report["diagnostics"].as_array().unwrap();
        let late = all.iter().find(|d| d["code"] == "habit_late").unwrap();
        assert_eq!(
            late["severity"], "info",
            "its machine can't be heard: {report}"
        );
    }
}
