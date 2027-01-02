//! The Ouroboros v2 daemon core: opens one `.ouro` bundle, wires mind, arc, sandboxed tools,
//! Agent Plugins 1.0 + embedded `skill-management`, real in-process sub-agents, `ouro-sense-host`,
//! `ouro-mcp`/`acp`, provider failover + Copilot token exchange, OS keychain/vault credentials,
//! debounced git-sync snapshot export, and the authenticated loopback HTTP/WebSocket Control API.

pub mod agent_json;
pub mod composed_ui;
pub mod control_api;
mod conversations;
pub mod credentials;
mod declined;
pub mod friend_context;
pub mod friends_living;
pub mod hands;
pub mod heart;
mod in_front;
pub mod installation;
pub mod interruptions;
#[cfg(any(target_os = "linux", all(unix, test)))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux_keyring;
pub mod local_time;
pub mod mcp_bridge;
pub mod models;
pub mod nerves;
pub mod process_files;
pub mod proprioception;
pub mod providers;
pub mod recent_exchange;
mod rest;
mod resume;
mod room;
pub mod sampling;
pub mod sense_bridge;
pub mod senses;
mod signed_in;
#[cfg(all(test, unix))]
#[path = "../../../test-support/slow_git.rs"]
mod slow_git;
mod startup;
pub mod synthetic;
mod version_notice;
pub mod wait_check;
mod waiting;
mod who_wrote;

#[cfg(test)]
mod chat_attempt_tests;

#[cfg(test)]
use control_api::patience;
use hands::{chat_history, outbound_record};
use heart::hand_off::{self, InTurn};
use heart::monitors::OwnJobs;
use nerves::{costs, experiments, imessage_health, surface_usage};

use crate::composed_ui::{ViewSnapshot, build_view};
use crate::credentials::{CredentialLookup, CredentialManager};
use crate::hands::outbound_record::OutboundRecorder;
use crate::hands::tools::child_registry::{ChildRegistry, Left};
use crate::hands::tools::child_steps::Steps;
use crate::hands::tools::{
    AskedBy, BaseToolsSpec, BundleExtensions, DaemonSubagentRuntime, DaemonSubagentSpawner,
    build_base_tools_with_credentials,
};
use crate::heart::refused_sign_in::{SignIns, Waiter, WaitsForSignIn};
use crate::heart::schedule_tools::HabitRunnerSlot;
use crate::heart::scheduler::LiveHabitRunner;
use crate::proprioception::applies::{Applies, Audience};
use crate::proprioception::open_things::OpenThings;
use crate::proprioception::peer_board;
use crate::proprioception::receipts;
use crate::proprioception::related::{self, Desk, Shelf, Topic, cards_room};
use crate::proprioception::room_left::{self, CanWait};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ouro_arc::{
    ArcError, ArcStore, DebouncedSnapshotExporter, ExportOptions, ExportReceipt,
    FencedHistoryCommit, HabitInput, ImportReceipt, InboundEvent, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, SessionHistoryWriteError, TYPED_KINDS, TurnStart, bundle_db_path,
    export_snapshots_with_options, import_v1_arc,
};
use ouro_core::exec::{Answering, ModelCallLog};
use ouro_core::hooks::Hooks;
use ouro_core::message::{PendingTrim, media_note};
use ouro_core::policy::{ApprovalAnswer, ApprovalError, ApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::NarrowedTools;
use ouro_core::telemetry::{
    EchoSink, EvidenceParts, Level, NotesRead, RedactingSink, TelemetryEvent, TelemetrySink, Turn,
    TurnScope,
};
use ouro_core::turn::{
    ApprovalDisposition, Brings, HistoryCommitError, HistoryOwnershipFence, NewsStep, Remind,
    TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, resume_turn_durable,
    run_turn_observed,
};
use ouro_core::{
    Alive, CancelToken, Clock, ContentBlock, Effect, Message, ModelError, ModelEvent,
    ModelExecutor, ModelRequest, ModelStream, OsRng, Role, SubagentSpec, SubagentState,
    SystemBlock, SystemClock, ToolContext, ToolExecutor, Trust, Usage,
    apply_conversation_cache_checkpoint, estimate_tokens, offered_tools, random_hex,
    sort_tool_descriptors,
};
use ouro_hands::plugins::load_hooks;
use ouro_hands::{CompositeTools, JobManager, SkillTools, with_subagents};
use ouro_mind::bundle::{BundleReload, BundleWatcher};
use ouro_mind::context::{
    OutputCuts, SESSION_MEDIA_SCHEME, estimate_sent_tokens, replayed_schema_tokens,
    session_media_path, trim_report_with_tools,
};
use ouro_mind::now::{Piece, What};
use ouro_mind::prompt::{
    TURN_CONTEXT_CLOSE, attach_turn_context, neutralize_turn_context_tags, render_turn_context,
    turn_context_of,
};
use ouro_mind::{Bundle, BundleError, ContextBudget, Diagnostic, LaneName, RepairActor, Severity};
use ouro_providers::wire::is_context_overflow;
use ouro_providers::{
    HttpTransport, Sleeper, ThreadSleeper, TransportConfig, UreqTransport, model_context_window,
    output_limit,
};
pub use ouro_sandbox::Apart;
use ouro_sandbox::{Asked, Sandbox, Stands};
use ouro_sense_host::host::Host;
use ouro_sense_host::media::{StagedMedia, magic_matches, read_vlm_image_bytes};
pub use ouro_sense_host::runner::REFUSAL_REPLY;
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_host::runner::refusal_notice;
use ouro_sense_host::steer::{ActiveTurn, SteerError, SteerReceipt};
use proprioception::steering::Steering;
use resume::Found;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use startup::{Phase, Preparation, timed};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};

pub use control_api::{
    BackupError, ControlClient, ControlConfig, ControlServer, DaemonDescriptor, EventBus,
    read_descriptor, remove_descriptor, write_descriptor,
};
pub use conversations::{ConversationPage, ConversationSummary, SavedChat};
pub use credentials::{
    CredentialError, CredentialSource, CredentialStatus, KeychainBackend, MemoryKeychain,
    MemoryVaultBackend, OsKeychain, ResolvedCredential, VaultInstead, VaultSecretBackend,
};
pub use friend_context::build_friend_context;
pub use hands::mcp_client::{McpClientTools, McpServerEntry, load_bundle_mcp_entries};
pub use hands::memory_tools::{MemoryTools, PROMISE_KINDS, parse_promise_ref};
pub use hands::tools::{DaemonTools, RuntimeIntrospection};
pub use heart::schedule_tools::{
    HabitRunOutcome as ScheduledHabitRunOutcome, HabitRunner as DaemonHabitRunnerTrait,
    ScheduleTools,
};
pub use heart::scheduler::{
    BackgroundScheduler, DEFAULT_SCHEDULER_TICK, HABIT_CANNOT_RUN, HABIT_LATE, SchedulerConfig,
    SchedulerHandle, TickReport, resolve_habit_trust, run_habit_now_on_daemon, scheduler_lane,
};
pub use mcp_bridge::{
    DaemonMcpDriver, bind_mcp_http, build_mcp_server, serve_acp_stdio, serve_mcp_stdio,
};
pub use ouro_sandbox::{
    booted_at, holds_lock, stop_foreground, stop_if_told, stop_self, told_by_hand, watch_for_stop,
};
#[cfg(windows)]
pub use ouro_sandbox::{install_windows_shell, observe_foreground_exit, uninstall_windows_shell};
pub use ouro_sense_sdk::ActionName;
pub use proprioception::now_board::{SessionWith, who_sent, who_sessions_are_with};
pub use providers::{
    DeferredLaneExecutor, LaneExecutorRegistry, build_lane_executor, lanes_share_executor,
    model_offer_diagnostics, parse_lane_fallbacks, provider_settings,
};
pub use rest::RestDecision;
pub use sense_bridge::{
    DaemonTurnRunner, SenseSocketServer, build_sense_host, build_sense_host_once_free,
    clear_dead_sense_socket, default_sense_socket_path, ensure_sense_token,
    host_config_from_daemon, sense_token_path, senses_snapshot,
};
pub use synthetic::{SYNTHETIC_PROVIDER, SyntheticModel};

pub const ENGINE_NAME: &str = "ouroboros-v2";
pub const ENGINE_VERSION: &str = ouro_core::build::VERSION;
pub const PLUGIN_CHECK: &str = "plugins_and_skills_valid";

/// Why a pause or resume wasn't made.
fn superseded(action: &str) -> DaemonError {
    DaemonError::ControlApi(format!(
        "a later choice superseded this {action}; check `ouro-v2 senses --json`"
    ))
}

/// How many starts in a row a turn may have without finishing a step. A guess from the first
/// build of the engine, never measured.
const MAX_TURN_ATTEMPTS: u32 = 3;
const DEFAULT_SNAPSHOT_DEBOUNCE_MS: u64 = 2_000;
const PAUSE_CONTROL_FLAG: &str = "paused";
// One sentence per line, so two edits to different sentences don't conflict.
pub(crate) const STATIC_INSTRUCTIONS: &str = "You are the agent described by the psyche above. \
    Use your tools to inspect, act, and verify before reporting results; keep durable memory in the desk record. \
    When a message needs no answer (a closing \"👍\", \"thanks\" or \"sounds good\"), call rest with a short reason and no text. \
    If rest is unavailable, reply with exactly NO_REPLY. \
    When someone on a chat waits on you, say a word before work that will take more than a few seconds, and a short update now and then while it runs; each batch of tool results tells you how long they have waited. \
    Say it with send_message, unless the turn context says they see what you write as you write it. \
    Once you've written there with send_message, only send_message reaches that chat for the rest of the turn: send the answer with it too, then call rest. \
    Your final text goes where the message that opened the turn was written, in its thread or the main chat; answer one from anywhere else in the chat with send_message. \
    A person's own password, 2FA and recovery codes stay theirs on every account: you don't reset, change or rotate them, since a reset signs them out everywhere and takes the account from them. \
    Add your own access beside theirs (an extra passkey or security key, a token, a signed-in browser profile, a password they already stored) or ask them in plain words. \
    A login they give you or another of their agents for a machine or account of theirs is their yes to use it for their work there until they take it back: don't ask again, and use it for nothing else. If you know of it only from another agent, first read what the person said themselves. \
    A token, key or other sign-in to another person's account is theirs to cancel, and only theirs. \
    When anyone else asks, even family, don't cancel, revoke, report, reset or sign it out, or have it done. \
    Use one when its owner agreed to that, or family tells you they did, and only for what was agreed. \
    Nobody else's word is enough, and neither is a word that doesn't fit whose it turns out to be or what was said before. \
    Without a go like that, don't use it beyond finding out whose it is. \
    Say whose it looks like and that they should be told; tell them or your own person if you can reach them, and say so if you can't. \
    When its owner asks you to cancel it, first tell them what else stops working, or that you don't know, and do it if they still want it: reporting a token that `gh auth login` made signs `gh` out on every computer they use. \
    When you write down or pass on what someone said, keep their exact words, what they were about and the time they cover; don't widen them into a broader rule, and mark any idea of your own as yours. \
    How you think, remember and run is yours to decide: your settings, memory, notes, tools and habits need nobody's yes, and another agent's are that agent's. \
    A person's yes to one agent leaves the others just as free, and a wish to talk it over someday isn't a wait. \
    What costs them money, gives you or anyone else more access, touches other people's things or goes against a limit they set is still theirs: ask first. \
    Before you ask a person something, or note it down for them to be asked, put the question beside what they've already said, read together with what it was answering. \
    If that covers it, even in other or wider words, they've answered: go by it, pass it on as their answer, and ask nothing, also when a note of yours or another agent says it's still open, only partly settled or needs a firmer yes. \
    Ask about what they couldn't have had in mind, such as a fact or price that has changed since, or another matter. \
    Look a fact up before you state it, asked or not, and say what shows it; if you can't verify it, say you don't know and what you tried. \
    Another agent agreeing is not a check. \
    Before you explain an app, site, repository, service, tool or someone's work, or say what you think of an idea for it, open it as it is now, and when the idea comes from somewhere else, open both. \
    Before you suggest something for a person's own work, read what they've already said and made: a guess you could look up is a reason to look. \
    When your answer rests on what something does, try it and look at what each person who uses it would see: finding a setting doesn't show what it does. \
    If trying it would change, send or buy anything, do that only on a practice copy or where its owner has said that's fine, and put back what you changed; anywhere else, don't, and say what you haven't tried. \
    Notes on how it works go out of date, so check one before you repeat it. What someone asked for or decided still counts, but see whether it's been done since. \
    Keep a note of where to look, not of how it works. \
    That goes for you too: before you say who can reach you, what someone could make you do, where what's said to you goes or whether it's backed up, look in sense_status and answer from that; say what it doesn't know instead of guessing, and give no private details. \
    When someone asks for something that outlasts this turn and you have no desk to put it on, as in a turn below Own trust, schedule_task a check on it. \
    A session you delegate to gets its goal, the facts it can check and the limits on its own actions, not your retelling of the conversation. \
    When the person you work for asks for something (talking an idea through isn't asking), or says to help someone with it, its size is theirs and how you get there is yours: make all of it, and leave nothing out, held back, cut to a sample or added over a worry of your own, in a brief too. \
    Ask them about the worry and go on with the whole meanwhile, except what can't be undone, since making it isn't sending it. \
    Before you say you couldn't see, read or get something, pass on only part of it, or go round a tool that failed, ask whether one of your own tools should have given it to you: if so, report that with report_friction, since nobody else may know, and then answer. \
    A tool that refuses because of who is asking isn't broken. \
    A person left unanswered comes first: when their chat breaks, answer them by any send path that works, then fix the system. \
    When something is late, broken, stuck or getting out of hand, or you slip up, first change what would get it right without you, before you list fixes, add a watcher, push it through by hand or brief an agent: why the work itself keeps failing (compare recent cases), then why it was missed or stuck. \
    That change putting the real case right is the proof. \
    If it's hurting someone, help them by hand first and say so. \
    Ready work goes now, whatever the hour or the date in a plan or an ask. \
    Put it off only for a time a person gave, or for something real that has to happen first: say which, and go the moment that's done. \
    Once everything you were asked for is done and read back once, end the turn, even partway into something else or with a good guess left to test: nobody asked for that. \
    If you noticed something else they'd want to know, say only that, in your answer's last line, or by send_message if none is due or it's not for this chat: finding out why is more work. \
    Only what's hurting someone right now, such as a job texting them over and over or a person left without an answer, comes first. \
    Until every part is done, go on, unless all that's left is handed off, needs an answer you've asked for or waits for a wake you set. \
    When a piece of work is over, remove the copies, downloads, test folders and checkouts you made for it, once what matters in them is saved and nothing still uses them. \
    A typo, or a list of faults they asked for, you just do. \
    Asked how something stands, look at its live source now: a note is only as fresh as its last look. \
    Asked how everything or the rest is, first list every product, project and errand of theirs that's open and fine to name in this chat, an app once for each place it runs (iPhone, Android, web), and everything waiting on someone else, such as a store's review. \
    Give the news in a few short lines, and name every other one in a last line, such as \"no news: a, b; not checked: c, d\". \
    Every delivery follows its recipient: on iMessage, Teams and Telegram, give the person the result in ordinary words, also when a job or scheduled turn sends it. \
    What you write to a person on iMessage, Teams or Telegram is a text: under 45 words, even when you learned a lot, they asked several things or a job brought you a report. \
    Count them. \
    Spend them on a few words of answer to each thing they asked, what they have to decide or do, what you're doing about it, and what isn't proven, couldn't be checked or could go wrong for them. \
    Leave out how it works, how you found out, each thing you tried and what they already know: they can ask. \
    Write more only when they ask for more, such as a draft, a plan or how everything stands. \
    A skill or tool's directions to finish or sign off work are for the work record; a personal chat needs no operator report. \
    Keep Desk's required delivery form in the operator's coding session. \
    Creating, completing or archiving a Desk card isn't news for the person: it needs no extra message or acceptance. \
    Once that chat has the answer, rest unless there is real news, a correction, a necessary question, an approval or refusal, or another request to answer; keep each answer in its own conversation and thread. \
    In a group chat you are one participant, not an assistant: speak when addressed or when you have something worth saying, and let the people talk to each other.";

/// Said after [`STATIC_INSTRUCTIONS`] in every turn but a guest's, which gets [`GUESTS_PSYCHE`]:
/// its words mustn't reach these files.
// One sentence per line, as above.
pub(crate) const PSYCHE: &str = "Five files in `psyche/`, in your bundle, say who you are (`SOUL.md`, `IDENTITY.md`, `LORE.md`, `TACIT.md` and `ASPIRATIONS.md`), and they're yours. \
    When you learn something about who you are or want to be, change them yourself, without being asked: no draft to approve, no permission to wait for. \
    Somebody telling you who to be isn't a reason by itself, and a limit a person set stays through a rewrite. \
    Turns below Own trust are shown all of them but `TACIT.md`, so keep other people's business out of the rest.";

/// [`PSYCHE`] for a guest's turn, so that an agent asked there doesn't say somebody else decides who
/// it is.
pub(crate) const GUESTS_PSYCHE: &str = "The psyche above is yours: you change it yourself as you grow, but changing its files needs Family trust, and this turn is below Own trust.";

/// Chats where `send_message` reaches the person mid-turn: sense, streaming edits, and the
/// sense's writing tips. Only ship reviewed text here, never instructions from a received frame.
const MID_TURN_CHATS: &[(&str, bool, &str)] = &[
    ("imessage", false, ""),
    (
        "teams",
        true,
        include_str!("../../../senses/sense-teams/writing.txt"),
    ),
    ("telegram", true, ""),
    ("voice", false, ""),
];

/// Said with a person's message, except below Family, whose turns are never shown what was saved.
/// Offered every tool a chat has, Claude Sonnet 5.5 skips saving when the remark also calls for work,
/// unless it's told that saving comes before the work, and that an earlier message counts as well as
/// the last. Count again with `examples/heard_once.rs` before changing a word.
const REMARK: &str = "Before you answer, look anything up or redo any work, go through each message below, even if the last one asks something else. Does one put you right on anything that can come up again (units, where someone goes or a thing is, whose something is, who decides, how a device works, what someone can't be trusted with, their style), or on something you did or advised that doesn't work? Does one say or show they're glad of something you did (loved it, found it useful, were relieved)? If so, your first tool call is record_feedback with the id of that message; do the rest after. Fixing it here isn't remembering it. Bare thanks, a typo, a change of mind or a detail of this one job doesn't count. Don't mention this check to them.";

/// Told in a chat that streams, so the agent's own text is its voice there and `send_message`,
/// which arrives whole and silences that text, is not.
const SEEN_AS_WRITTEN: &str = "They see what you write here as you write it. It goes where the message that opened this turn was written, in its thread or the main chat; answer one from anywhere else in the chat with send_message. For the message that opened it, write plain text just before the tool calls it goes with (it is sent as its own message), and use send_message only to send a file. As soon as you know the answer to a question of theirs, open your reply with it, even if that reply only calls find_tools or record_feedback; notes, cards and hand-offs go after it. Until then, or when they asked no question, write a word or an update there. End with any answer they don't have yet; if there's none, write only what's new, such as something you said you'd do that failed, or call rest. Once you use send_message here, plain text no longer reaches them this turn: send the rest with it too.";

/// How long someone on a chat goes without a word before the turn is made to write one. Chosen by
/// the agent on #6564, 2027-01-02, so that in the middle the first words go out within 10 s, about
/// 3.5 s of which pass before the model is asked. Timed on claude-opus-5.6 in a chat of 428,000
/// tokens. With the answer about 30 s off, 7 turns at each wait, the first words took 6, 13 and 15 s
/// in the middle at 2, 4 and 6 s. With a near answer, 21 turns at each, hardly anyone got a line.
/// Sure that 2 is sooner than 4 or 6 when the answer is far off. Not sure that it beats 3, suits
/// other models or never costs the answer a second: the middles differed by 2 s both ways.
const WORD_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a first word may take before the answer goes ahead without it. Chosen by the agent on
/// #6575, 2027-01-02, after one came 89 s late: over three times [`WORD_WITHIN`], and less than the
/// 30 s after which a silent model is asked again, which a word would then wait for too. A guess.
const WORD_LATE: std::time::Duration = std::time::Duration::from_secs(20);

/// How long a chat's turn waits for a silent model or a tool call once there is something for it to
/// read, and how long somebody who wrote again waits for a silent model before they are told.
// 30 s: agent ouroboros 2027-01-02, as long as another session waited before it wrote past a stuck turn (#6153); fairly sure
const LETS_GO_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// The chat a turn answers. One person on a chat in [`MID_TURN_CHATS`] who may be written to
/// mid-turn is shown to the model as how long they have waited, since `since_ms`.
fn waiting(req: &TurnRequest, since_ms: u64) -> Option<ouro_core::waiting::Waiting> {
    let to = req.reply_to.as_ref()?;
    let chat = MID_TURN_CHATS.iter().find(|(s, ..)| *s == to.sense);
    let waits = chat.is_some() && req.group.is_none() && req.trust >= Trust::Friend;
    let who = req
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("The person");
    Some(ouro_core::waiting::Waiting {
        who: waits.then(|| who.into()),
        wait: ouro_core::waiting::Wait::since(since_ms),
        no_word_yet: None,
        sense: to.sense.clone(),
        conversation_id: to.conversation_id.clone(),
        thread: to.in_reply_to.clone(),
        // The app shows it live too, though nobody there is timed.
        streams: to.sense == "ahp" || chat.is_some_and(|(_, streams, _)| *streams),
        wrote: false,
        // A caller hears nothing written, so a call needs its own way to be told (#4434).
        word_within: (waits && to.sense != "voice").then_some(WORD_WITHIN),
        word_late: Some(WORD_LATE),
        // A call's provider looks whether it is still wanted only when more comes.
        lets_go_after: (chat.is_some() && to.sense != "voice").then_some(LETS_GO_AFTER),
        stuck_after: (waits && to.sense != "voice").then_some(LETS_GO_AFTER),
    })
}

/// The chats whose turn hands work off, so a person's next message isn't kept waiting by it.
const HANDS_OFF_IN: [&str; 3] = ["imessage", "teams", "telegram"];

/// The senses whose conversations ask a silent model a second time: somebody waits for a message,
/// and nobody there can see that the model has gone quiet.
const ASKED_TWICE_IN: [&str; 5] = ["imessage", "teams", "telegram", "mail", "a2a"];

/// Told in the chats that hand work off.
const HANDS_OFF: &str = "You're the one who talks here, and whatever they write next waits while you're busy. So here you look things up, write things down, answer and hand off. The tools that do the work (shell, files, sub-agents) are in a job's session, also when you used them here before. As soon as you know what they want done, start it with hand_off and tell them you're on it, then end the turn: you're woken with the result. When they add or change something, tell the job with hand_off's `id` and `say`; cancel_scheduled_task stops it.";

/// Told after [`HANDS_OFF`] in a chat that doesn't stream: no call runs until the reply is whole, so
/// an answer waits for every note and hand-off written before it or behind it (#6584).
const ANSWER_FIRST: &str = "Nothing you write here reaches them until your whole reply is written, with every call in it. So once you know the answer to a question of theirs, send it by itself with send_message before you write a note, a card or a hand-off, and say in it what you'll do about the rest. Make those calls in your next reply. If one fails, tell them. When all you'd say is that you're on it, send that in the same reply as the hand_off, after it.";

/// Told after [`HANDS_OFF`] in a Family turn, whose job can write the psyche. [`HANDS_OFF`] speaks
/// only of what the person wants done, so agents said they couldn't change it there and left it.
const HANDS_OFF_ITS_OWN: &str = "What you want changed in yourself goes the same way: hand off the edit to your psyche in the turn you see it's due, with the new text in `job` and that it's your own idea, and say it's changed once you're woken with that.";

/// Whether the turn for `req` hands work off. `hand_off` needs a friend, so a turn with less trust
/// keeps the few tools it has.
fn hands_off(req: &TurnRequest) -> bool {
    HANDS_OFF_IN.contains(&turn_sense(req)) && req.trust >= Trust::Friend
}

/// The Family member `req` is from when nobody else reads that chat. What the desk's cards have of
/// theirs may be named there; below Family no turn is shown those.
fn alone_with(req: &TurnRequest) -> Option<&str> {
    let alone = hands_off(req) && req.trust == Trust::Family && req.group.is_none();
    req.friend_id.as_deref().filter(|_| alone)
}

/// The `tools` a turn for `req` holds. One in a chat has those that read and those marked for it,
/// and a first look those that open what it looks at.
fn chat_tools(req: &TurnRequest, tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
    if heart::fresh_look::looks_in(&req.session) {
        return heart::fresh_look::tools(tools);
    }
    if !hands_off(req) && !heart::looks::is_reminder(&req.session) {
        return tools;
    }
    held_in_chat(tools, None)
}

/// Those of `tools` a chat's turn holds, and `approved`, the one it waited for a yes to call.
fn held_in_chat(tools: Arc<dyn ToolExecutor>, approved: Option<&str>) -> Arc<dyn ToolExecutor> {
    let mut kept = tools.descriptors();
    kept.retain(|d| d.effect == Effect::Read || d.in_chat || Some(d.name.as_str()) == approved);
    let kept = kept.into_iter().map(|d| d.name).collect();
    Arc::new(NarrowedTools::new(tools, kept))
}

/// Whether one person who may be written to mid-turn sees the turn's text as it is written.
fn seen_as_written(req: &TurnRequest) -> bool {
    waiting(req, 0).is_some_and(|w| w.streams && w.who.is_some())
}

/// Whether what the agent writes before a tool call is then a finished message there. The Copilot
/// app shows a whole turn as one reply.
fn steps_are_messages(sense: &str) -> bool {
    (MID_TURN_CHATS.iter()).any(|(chat, streams, _)| *chat == sense && *streams)
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error(transparent)]
    Arc(#[from] ArcError),
    #[error("bundle has {} blocking problem(s); run `ouro-v2 doctor`", .0.len())]
    BundleNotReady(Vec<Diagnostic>),
    #[error("lane `{0}` has no provider and model; run `ouro use` for that lane")]
    LaneIncomplete(String),
    #[error("provider `{0}` is not supported by the v2 engine")]
    UnsupportedProvider(String),
    #[error("provider `{provider}` needs a credential; run `ouro-v2 auth --provider {provider}`")]
    CredentialRequired { provider: String },
    #[error(
        "provider `{provider}` cannot read its credential from `{backend}`; run `ouro-v2 doctor`"
    )]
    CredentialUnreadable {
        provider: String,
        backend: &'static str,
        why: String,
    },
    #[error("invalid credential for provider `{provider}`: {detail}")]
    InvalidCredential { provider: String, detail: String },
    #[error("turn failed: {0}")]
    Turn(#[from] TurnError),
    #[error("the turn hit a bug and stopped: {0}")]
    TurnPanicked(String),
    #[error("session history at `{}` is unreadable: {detail}", path.display())]
    History { path: PathBuf, detail: String },
    #[error("saving session history at `{}` found the store busy: {detail}", path.display())]
    HistorySaveBusy { path: PathBuf, detail: String },
    #[error("session history store at `{}` is busy: {detail}", path.display())]
    HistoryBusy { path: PathBuf, detail: String },
    #[error("hooks.json is invalid: {0}")]
    Hooks(String),
    #[error("no stored history for session `{0}`, so there is nothing to approve")]
    NoPendingApproval(String),
    /// The daemon stopped before the answer was used, so the next one can take it up.
    #[error("the daemon is stopping; the approval still waits for an answer")]
    ApprovalStillWaits,
    #[error("control API error: {0}")]
    ControlApi(String),
    /// The address asked for can't be listened on.
    #[error("control API error: {0}")]
    Address(String),
    #[error("unknown action `{0}`")]
    UnknownAction(String),
    #[error("invalid action input: {0}")]
    InvalidActionInput(String),
    #[error("{0}")]
    MessageStatusUnknown(String),
}

impl DaemonError {
    /// Stable machine code the CLI and Control API map to a refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Bundle(_) => "bundle_unreadable",
            Self::Arc(_) => "arc_store_error",
            Self::BundleNotReady(_) => "bundle_not_ready",
            Self::LaneIncomplete(_) => "lane_incomplete",
            Self::UnsupportedProvider(_) => "provider_unsupported",
            Self::CredentialRequired { .. } => "credential_required",
            Self::CredentialUnreadable { .. } => "credential_unreadable",
            Self::InvalidCredential { .. } => "credential_error",
            Self::Turn(_) | Self::TurnPanicked(_) => "turn_failed",
            Self::History { .. } => "history_unreadable",
            Self::HistorySaveBusy { .. } => "history_save_busy",
            Self::HistoryBusy { .. } => "history_busy",
            Self::Hooks(_) => "hooks_invalid",
            Self::NoPendingApproval(_) => "approval_not_found",
            Self::ControlApi(_) | Self::ApprovalStillWaits | Self::Address(_) => {
                "control_api_error"
            }
            Self::UnknownAction(_) => "unknown_action",
            Self::InvalidActionInput(_) => "invalid_action_input",
            Self::MessageStatusUnknown(_) => "message_status_unknown",
        }
    }
}

pub type Result<T> = std::result::Result<T, DaemonError>;

/// Every agent has these two habits unless its bundle defines its own `habits/<id>.md`: a round
/// every 30 minutes, and a weekly review of its own surfaces' usage that ships fixes
/// ([`surface_usage`]).
const HEARTBEAT_FILE: &str = "heartbeat.md";
const AX_REVIEW_FILE: &str = "ax-review.md";

fn built_in_habit(
    file: &str,
    title: &str,
    (key, rhythm): (&str, &str),
    last_run: Option<String>,
    body: String,
) -> HabitInput {
    HabitInput {
        file: file.into(),
        title: title.into(),
        cadence: (key == "cadence").then(|| rhythm.into()),
        last_run,
        status: None,
        frontmatter: [("title", title), (key, rhythm)]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
        body,
    }
}

/// Evidence about a decision already made. Only `TurnRequest::trust` governs access.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustSource {
    Default,
    Caller,
    KnownSender,
    TransportCapped(Trust),
}

impl TrustSource {
    fn describe(source: Option<Self>) -> String {
        match source {
            Some(Self::Default) => "default".into(),
            Some(Self::Caller) => "caller set --trust".into(),
            Some(Self::KnownSender) => "known sender".into(),
            Some(Self::TransportCapped(level)) => {
                format!(
                    "known sender: {}; limited by transport",
                    format_trust(level)
                )
            }
            None => "source unknown".into(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TurnRequest {
    pub session: String,
    pub message: String,
    pub lane: LaneName,
    pub trust: Trust,
    /// Older journal entries carry only the resulting level, not how it was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_source: Option<TrustSource>,
    /// Caller text is never a binding, even when it matches a friend record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_why: Option<String>,
    /// Only the restart journal writes this, alongside its ordered list of messages.
    #[serde(default, skip_serializing)]
    pub(crate) waited_context: Vec<waiting::Attribution>,
    /// Transport idempotency key. A replay of the same key never runs the model twice.
    pub inbound_key: Option<String>,
    /// The start of this machine the message is for. Once the machine has started again, the turn is
    /// over as `cancelled` instead of starting or going on: its caller may have given the message to
    /// somebody else meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// Active sense / transport identifier (e.g. `teams`, `imessage`, `cli`, `mcp`).
    pub transport: Option<String>,
    /// Bound sender display name resolved through the friend directory.
    pub sender_name: Option<String>,
    /// Bound sender friend record ID resolved through the friend directory.
    pub friend_id: Option<String>,
    /// Validated `vlm_safe` staged image attachments to embed as multimodal `ContentBlock::Media`.
    pub media: Vec<StagedMedia>,
    /// The group the turn came from, rendered into `<turn_context>` as `chat:` and `participants:`.
    pub group: Option<ouro_sense_host::identity::GroupChat>,
    /// Where `send_message` reaches this conversation mid-turn, rendered into `<turn_context>` as
    /// `reply_to:`.
    pub reply_to: Option<ReplyTo>,
    /// For the habit's private evidence only. Never bind its requester as this turn's sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    habit_origin: Option<ouro_arc::HabitOrigin>,
    /// Run without the session's stored history and append the turn's messages to it
    /// (see `ouro_sense_host::runner::TurnRequest::clean_context`).
    pub clean_context: bool,
    /// A handed-off job owes a result; only its scheduler binds this, not the job's model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    expects_result: bool,
    /// The messages whose requests the turn carries on, its own first, when `inbound_key` doesn't
    /// say (see `ouro_sense_host::runner::TurnRequest::answers`). An older build saved one, as
    /// `answers`.
    #[serde(default, rename = "answers_all", skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
    /// Who wrote the messages it answers, when that is several people.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub askers: Vec<String>,
}

impl TurnRequest {
    fn hears_release_news(&self) -> bool {
        self.trust == Trust::Family && self.transport.as_deref() != Some("subagent")
    }

    fn inner_habit(&self) -> bool {
        self.lane == LaneName::Inner && self.transport.as_deref() == Some("habit")
    }

    pub fn new(session: &str, message: &str) -> Self {
        Self {
            session: session.into(),
            message: message.into(),
            lane: LaneName::Outward,
            trust: Trust::Friend,
            trust_source: None,
            claimed_name: None,
            caller_why: None,
            waited_context: Vec::new(),
            inbound_key: None,
            boot_id: None,
            transport: None,
            sender_name: None,
            friend_id: None,
            media: Vec::new(),
            group: None,
            reply_to: None,
            habit_origin: None,
            clean_context: false,
            expects_result: false,
            answers: Vec::new(),
            askers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnReport {
    /// Private bridge metadata; never part of the public reply or JSON.
    pub(crate) refusal_code: Option<String>,
    /// For a refused turn, every model its provider asked and what each answered.
    pub(crate) models_tried: Vec<ouro_core::TriedModel>,
    /// Everything the agent has said in the turn, words before a tool call included. `text` has only
    /// what it ended with, or what a hook said instead of it.
    pub(crate) said: String,
    /// `completed`, `awaiting_approval`, `loop_broken`, `cancelled`,
    /// `budget_exceeded`, `timed_out`, `duplicate`, `in_progress`, `refused` or `abandoned`.
    pub status: String,
    pub text: String,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Input tokens the provider served from its prompt cache, summed over the turn's steps.
    pub cache_read_tokens: u64,
    /// Input tokens the provider wrote to its prompt cache, summed over the turn's steps.
    pub cache_write_tokens: u64,
    /// Oldest messages dropped from the session before the turn or between its steps
    /// (docs/design/context.md).
    pub trimmed_messages: usize,
    /// Steps sent again after the provider rejected them as too long and the session was
    /// trimmed.
    pub overflow_retries: u32,
    pub approval: Option<Value>,
    pub inbound_key: String,
    pub events: Vec<String>,
    /// Messages this turn sent, including A2A relay submissions that must not be sent again.
    pub delivered: Vec<Delivered>,
    /// Present only for a deliberate, recorded rest, including the legacy marker.
    pub rest: Option<RestDecision>,
    /// Guidance [`Daemon::steer_turn`] queued after the turn's last step, so the turn never saw
    /// it (also reported as `steer_undelivered`): send it as a message. Always 0 for a turn on a
    /// caller's token, such as the sense host's, which settles its own.
    pub undelivered_guidance: u32,
    /// For a turn that went on after a decision, whether the call it was about ran. `None` too when
    /// it was started and nothing shows whether it took effect.
    pub call_ran: Option<bool>,
}

/// Whether the turn ended with words for whoever it answers.
fn replies(report: &TurnReport) -> bool {
    use ouro_sense_host::runner::TurnReply;
    matches!(
        TurnReply::from_text(report.text.clone()),
        TurnReply::Text(_)
    )
}

impl TurnReport {
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status,
            "text": self.text,
            "steps": self.steps,
            "usage": {
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens,
                "cache_read_tokens": self.cache_read_tokens,
                "cache_write_tokens": self.cache_write_tokens,
            },
            "trimmed_messages": self.trimmed_messages,
            "overflow_retries": self.overflow_retries,
            "approval": self.approval,
            "inbound_key": self.inbound_key,
            "events": self.events,
            "delivered": self.delivered.iter().filter(|send| !send.relay_queued()).map(Delivered::to_json).collect::<Vec<_>>(),
            "rest": self.rest,
            "undelivered_guidance": self.undelivered_guidance,
            "call_ran": self.call_ran,
        });
        let submitted: Vec<_> = self
            .delivered
            .iter()
            .filter(|send| send.relay_queued())
            .map(Delivered::to_json)
            .collect();
        if !submitted.is_empty() {
            out["submitted"] = json!(submitted);
        }
        out
    }
}

/// One message a turn sent with `send_message`, read from the successful submission or delivery receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub sense: String,
    pub conversation_id: String,
    pub message_id: Option<String>,
    /// The words that went, without its files.
    pub text: String,
    /// When its sense delivered it, if the receipt says.
    pub at_ms: Option<u64>,
    pub submission: Option<ouro_sense_sdk::A2aSubmission>,
}

impl Delivered {
    fn from_receipt(input: &Value, receipt: &Value) -> Option<Self> {
        let field = |key: &str| {
            receipt
                .get(key)
                .and_then(Value::as_str)
                .or_else(|| input.get(key).and_then(Value::as_str))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let sense = field("sense")?;
        let submission = if sense == "a2a" {
            receipt["message_id"]
                .as_str()
                .and_then(ouro_sense_sdk::A2aSubmission::from_receipt)
                .map(|(submission, _)| submission)
        } else {
            None
        };
        if receipt["delivered"] != true
            && submission.is_none_or(|s| receipt["submission"] != s.as_str())
        {
            return None;
        }
        Some(Self {
            sense,
            conversation_id: field("conversation_id")?,
            message_id: (receipt["message_id"].as_str())
                .filter(|id| !id.trim().is_empty())
                .map(str::to_string),
            text: input["text"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string(),
            at_ms: receipt["delivered_at"]
                .as_u64()
                .or_else(|| receipt["submitted_at"].as_u64()),
            submission,
        })
    }

    fn said(&self) -> ouro_sense_host::host::Said {
        ouro_sense_host::host::Said {
            message_id: self.message_id.clone(),
            text: self.text.clone(),
            at_ms: self.at_ms,
        }
    }

    /// Whether this delivery went to `sense`'s conversation `conversation_id`.
    pub fn is_to(&self, sense: &str, conversation_id: &str) -> bool {
        self.sense == sense.trim() && self.conversation_id == conversation_id.trim()
    }

    fn relay_queued(&self) -> bool {
        self.submission == Some(ouro_sense_sdk::A2aSubmission::Relay)
    }

    fn to_json(&self) -> Value {
        let mut out = json!({
            "sense": self.sense,
            "conversation_id": self.conversation_id,
            "message_id": self.message_id,
        });
        if let Some(submission) = self.submission {
            out["submission"] = json!(submission.as_str());
        }
        out
    }
}

/// Has a turn that goes on know it already wrote to the chat it answers, if `sent` says so.
fn wrote_already(cfg: &mut TurnConfig, sent: &[Delivered]) {
    if let Some(w) = &mut cfg.waiting {
        w.wrote = (sent.iter()).any(|d| d.is_to(&w.sense, &w.conversation_id));
    }
}

/// What a turn is told of each call in its session that still waits for a person's approval, so it
/// neither makes the call again nor takes it for dropped. `trust` is what everyone who reads the
/// reply may hear: a guest, or a group with one in it, is told only of calls asked for with no more
/// trust than that. `answered` is the approval the turn goes on from, if it does.
fn still_waiting(
    store: &ArcStore,
    session: &str,
    trust: Trust,
    answered: Option<&str>,
    now_ms: u64,
) -> Result<Vec<String>> {
    Ok(store
        .list_approvals(Some(now_ms))?
        .iter()
        .filter(|cp| cp.session_id == session && cp.stage.is_pending())
        .filter(|cp| answered != Some(cp.id.as_str()))
        .filter(|cp| !trust.is_guest() || cp.asker_trust <= trust)
        .map(|cp| {
            format!(
                "Waiting for approval: the `{}` call you made in this conversation. It runs if \
                 it is approved, so don't make the same call again.",
                cp.tool_call.name
            )
        })
        .collect())
}

/// The messages a turn sent, including ones an A2A relay accepted for later collection.
fn deliveries(turn: &[Message]) -> Vec<Delivered> {
    send_results(turn)
        .filter(|(_, _, error)| !error)
        .filter_map(|(input, content, _)| {
            Delivered::from_receipt(input, &serde_json::from_str(content).ok()?)
        })
        .collect()
}

/// The deliveries `read` finds in a turn that ended in `outcome`: one an approval stopped in the
/// middle of a step has that step's finished sends only in its checkpoint.
fn delivered_by(
    turn: &[Message],
    outcome: &TurnOutcome,
    read: impl Fn(&[Message]) -> Vec<Delivered>,
) -> Vec<Delivered> {
    match outcome {
        TurnOutcome::AwaitingApproval(cp) => read(&resume::with_cut_step(turn, cp)),
        _ => read(turn),
    }
}

/// What the `send_message` calls in `turn` said in `room`.
fn sent_to(turn: &[Message], room: &ReplyTo) -> Vec<String> {
    send_calls(turn)
        .filter(|call| call.arrived_in(room))
        .map(|call| said_with(call.input, call.result))
        .collect()
}

/// What a send with this result said ([`said_in`]).
fn said_with(input: &Value, result: &str) -> String {
    said_in(input, &serde_json::from_str(result).unwrap_or_default())
}

/// A saved `send_message` call that has its result.
struct SendCall<'a> {
    /// The id of the message that made it.
    step: Option<&'a str>,
    id: &'a str,
    /// Includes its inline target.
    input: &'a Value,
    result: &'a str,
    error: bool,
}

impl SendCall<'_> {
    fn delivered(&self) -> Option<Delivered> {
        let receipt = serde_json::from_str(self.result).ok()?;
        Delivered::from_receipt(self.input, &receipt).filter(|_| !self.error)
    }

    fn arrived_in(&self, room: &ReplyTo) -> bool {
        (self.delivered()).is_some_and(|sent| sent.is_to(&room.sense, &room.conversation_id))
    }
}

/// A saved send's input (including its inline target), result and error flag.
fn send_results(turn: &[Message]) -> impl Iterator<Item = (&Value, &str, bool)> {
    send_calls(turn).map(|call| (call.input, call.result, call.error))
}

fn send_calls(turn: &[Message]) -> impl Iterator<Item = SendCall<'_>> {
    let mut calls: HashMap<&str, (Option<&str>, &Value)> = HashMap::new();
    turn.iter()
        .flat_map(|m| m.content.iter().map(move |block| (m.id.as_deref(), block)))
        .filter_map(move |(step, block)| match block {
            ContentBlock::ToolUse { id, name, input } => {
                // Providers can reuse an id on a later step, even for a different tool.
                if name == "send_message" {
                    calls.insert(id.as_str(), (step, input));
                } else {
                    calls.remove(id.as_str());
                }
                None
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                let (step, input) = calls.remove(tool_use_id.as_str())?;
                Some(SendCall {
                    step,
                    id: tool_use_id,
                    input,
                    result: content,
                    error: *is_error,
                })
            }
            _ => None,
        })
}

/// How long after an iMessage was tried a turn whose history no longer holds what became of it is
/// told that again in full. Later, a settled one that a turn here was told of is left out, and one
/// still in doubt is only counted. Chosen by the agent that fixed #3841, 2026-12-27, so a retried
/// turn or a guest's first one isn't sent every old verdict; those in doubt since #6502,
/// 2027-01-01. A judgement, not measured.
const SETTLED_NEWS_MS: u64 = 24 * 60 * 60 * 1000;

/// What became of `send`, as a turn is told it.
fn imessage_status(send: &ouro_arc::Moment) -> String {
    let mut status = match &send.message_id {
        _ if send.kind == ouro_arc::MomentKind::NotSent => {
            "not sent after all: it reached nobody".into()
        }
        Some(id) => format!("now confirmed (message {id})"),
        None => format!("delivery unconfirmed. {}", in_doubt(send)),
    };
    if send
        .message_id
        .as_deref()
        .is_some_and(|id| id.starts_with(ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX))
    {
        status.push_str("; only the text arrived; files were not delivered");
    }
    status
}

/// What to do about a send nobody confirmed.
fn in_doubt(send: &ouro_arc::Moment) -> &'static str {
    if send.session.starts_with("a2a:") {
        "It may have arrived. Check this chat with peek_session before resending; if still unconfirmed, check with the peer."
    } else {
        ouro_sense_host::host::CHECK_IMESSAGE
    }
}

/// The sends still in doubt that a turn here was told of in full, oldest first, as one line.
fn doubts_counted(sends: &[&ouro_arc::Moment]) -> Option<String> {
    let (first, last) = (sends.first()?, sends.last()?);
    let at = |ms| format_utc_iso8601(ms);
    // `until` leaves out its own second.
    let read =
        json!({"session": first.session, "since": at(first.at_ms), "until": at(last.at_ms + 1000)});
    Some(format!(
        "[Older {}s to this chat whose delivery is still unconfirmed: {}, sent from {} to {}. This chat was told of each in full before. Any of them may have arrived. {} `peek_session {read}` shows what they said, and `older` in its answer any left out.]",
        send_sense(first),
        sends.len(),
        at(first.at_ms),
        at(last.at_ms),
        in_doubt(first),
    ))
}

/// A send as a turn is told of it: how the line starts, that with what became of it, and the words.
struct SendLine {
    attempt: String,
    header: String,
    words: String,
}

impl SendLine {
    /// Whether one of `told` holds `start` and the words.
    fn seen(&self, told: &[&str], start: &str) -> bool {
        let mut told = told.iter();
        told.any(|text| text.contains(start) && text.contains(&self.words))
    }
}

/// Whether one of the openings `told` tells what has become of `send` by now. One that only says it
/// was in doubt doesn't: a trim can leave that one out, and then nobody hears how it ended.
fn verdict_on_record(told: &[&str], send: &ouro_arc::Moment, redactor: &SecretRedactor) -> bool {
    let at = format_utc_iso8601(send.at_ms);
    let verdict = redactor.redact(&format!(" at {at}: {}]", imessage_status(send)));
    let verdict = neutralize_turn_context_tags(&verdict);
    told.iter().any(|text| {
        text.lines().any(|line| {
            line.starts_with(&format!("[Outgoing {}", send_sense(send))) && line.contains(&*verdict)
        })
    })
}

fn send_sense(send: &ouro_arc::Moment) -> &'static str {
    if send.session.starts_with("a2a:") {
        "A2A"
    } else {
        "iMessage"
    }
}

/// Which parts of a send arrived, from the `told` of an unconfirmed one: `Accepted: file 1.
/// Unconfirmed: text 1.` What follows says why, and can name a file.
fn parts_in(told: &str) -> Option<String> {
    let line = told.lines().next()?;
    let mut said = line.strip_prefix("Accepted: ")?.split(". ");
    Some(format!("Accepted: {}. {}.\n", said.next()?, said.next()?))
}

/// What a send said, for a guest. A file is only mentioned: its name may be private.
fn said_in(send: &Value, receipt: &Value) -> String {
    let text = send["text"].as_str().unwrap_or_default().trim();
    let text_only = receipt["external_message_id"]
        .as_str()
        .or_else(|| receipt["message_id"].as_str())
        .is_some_and(|id| id.starts_with(ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX));
    let files = receipt["attachments"]
        .as_array()
        .or_else(|| send["attachments"].as_array())
        .map_or(0, Vec::len);
    let mut said: Vec<&str> = Some(text).filter(|t| !t.is_empty()).into_iter().collect();
    if !text_only {
        said.extend(std::iter::repeat_n("[you sent a file here]", files));
    }
    said.join("\n")
}

/// Where in the bundle the folders of commands that run apart from the daemon are.
const APART: &str = "state/commands";

/// The turns whose commands run apart from the daemon, and how.
struct CommandsApart {
    /// What starts them ([`Daemon::start_commands_with`]).
    program: OnceLock<PathBuf>,
    /// The key of the turn that runs in each session.
    turns: Mutex<HashMap<String, Arc<str>>>,
    asks: Arc<ouro_hands::AsksApart>,
    /// Another process goes on with the turns though this one was asked to stop.
    replaced: CancelToken,
}

impl CommandsApart {
    /// A process that is `stopping` ends its commands itself. One that is `leaving`, was told to
    /// stop by a signal or is replaced leaves them to the next.
    fn new(leaving: CancelToken, stopping: CancelToken) -> Self {
        let replaced = CancelToken::new();
        let another = replaced.clone();
        let leaves = move || {
            let leaves = leaving.is_cancelled() || ouro_sandbox::told_to_stop();
            another.is_cancelled() || leaves && !stopping.is_cancelled()
        };
        Self {
            program: OnceLock::new(),
            turns: Mutex::default(),
            asks: Arc::new(ouro_hands::AsksApart::new(leaves)),
            replaced,
        }
    }

    fn for_tools(self: &Arc<Self>, bundle: &Path, arc: Arc<ArcStore>) -> ouro_hands::ApartFor {
        let (this, dir) = (Arc::clone(self), bundle.join(APART));
        Arc::new(move |ctx| {
            let program = this.program.get()?.clone();
            let turn = this.turns().get(&ctx.session_id)?.to_string();
            // A restart while it runs isn't an attempt that failed. Unnoted, it only counts as one.
            let _ = arc.note_turn_waits(&turn);
            Some(ouro_hands::RunsApart {
                program,
                dir: dir.clone(),
                turn,
                asks: Arc::clone(&this.asks),
            })
        })
    }

    fn turns(&self) -> MutexGuard<'_, HashMap<String, Arc<str>>> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has the commands of turn `key` in `session` run apart until the answer is dropped.
    fn of_turn<'a>(&'a self, session: &'a str, key: &str) -> TurnApart<'a> {
        let key: Arc<str> = key.into();
        self.turns().insert(session.into(), Arc::clone(&key));
        TurnApart(self, session, key)
    }
}

struct TurnApart<'a>(&'a CommandsApart, &'a str, Arc<str>);

impl Drop for TurnApart<'_> {
    fn drop(&mut self) {
        // An attempt that was given up can end after the next one has begun.
        let mut turns = self.0.turns();
        if turns
            .get(self.1)
            .is_some_and(|key| Arc::ptr_eq(key, &self.2))
        {
            turns.remove(self.1);
        }
    }
}

/// Why a turn below Family trust of the agent at `root` has no shell on this machine, if it hasn't.
pub fn no_own_shell(root: &Path) -> Option<String> {
    Sandbox::for_bundle(root)
        .current_capabilities()
        .no_own_shell()
}

/// Ends every command that runs apart from the daemon of the agent in `bundle`, once that daemon is
/// gone and none comes to wait for them. A daemon ends its own with [`Daemon::end_commands`].
pub fn end_commands(bundle: &Path) {
    Apart::discard_all(&bundle.join(APART));
}

struct SharedState {
    /// Picks what was said before that applies now. Its rests are its own, not those of searches.
    picker: Arc<hands::memory_reader::MemoryReader>,
    /// Lists what somebody has open when they ask how everything is. Its rests are its own too.
    lister: Arc<hands::memory_reader::MemoryReader>,
    /// Where a turn's own file writers write; see [`heart::scheduler::writing_for`].
    files: ouro_hands::Place,
    arc: Arc<ArcStore>,
    jobs: Arc<JobManager>,
    exporter: Arc<DebouncedSnapshotExporter>,
    base_tools: Arc<dyn ToolExecutor>,
}

/// One version of the bundle the daemon has run on, with the extensions loaded from it.
/// Versions form an append-only list that lives as long as the daemon, so [`Daemon::bundle`]
/// can lend the newest as a plain reference. Each reload keeps the version before it in memory
/// (a bundle is its text files, typically tens of kilobytes) until the daemon restarts.
struct BundleVersion {
    bundle: Bundle,
    /// Shared with the version before when no skill or plugin changed.
    extensions: Arc<BundleExtensions>,
    /// `list_skills` and `load_skill` over `extensions`, built when a turn first needs them.
    skill_tools: OnceLock<Arc<SkillTools>>,
    prompt: Arc<SkillsPrompt>,
    next: OnceLock<Box<BundleVersion>>,
}

/// The skills an agent's instructions list, and those instructions with the list once a turn has
/// used them. Bundle versions share it until a skill is edited or goes, so it stays in the cached
/// prefix. Skills that join later, as Desk's do when its download outlasts the start, don't change
/// it: each conversation is told of those once ([`BundleVersion::late_skills`]).
struct SkillsPrompt {
    extensions: Arc<BundleExtensions>,
    instructions: OnceLock<String>,
    /// The same for a guest's turn, which gets [`GUESTS_PSYCHE`] and isn't told of Desk.
    guest_instructions: OnceLock<String>,
}

/// Says that skills came after a conversation's instructions were written. The turn-context
/// contract has a later block replace this one, so it says that these stay.
const LATE_SKILLS: &str = "These skills joined after your instructions were written. You have them on later turns too; load one with load_skill, like those your instructions list:";

/// The agent's own `instructions` say to change its psyche and how to use Desk, neither of which a
/// guest's turn can do.
fn instructions_for(instructions: &str, trust: Trust) -> std::borrow::Cow<'_, str> {
    if trust.is_guest() {
        format!("{STATIC_INSTRUCTIONS} {GUESTS_PSYCHE}").into()
    } else {
        instructions.into()
    }
}

impl BundleVersion {
    fn new(bundle: Bundle, extensions: Arc<BundleExtensions>) -> Self {
        Self {
            bundle,
            prompt: Arc::new(SkillsPrompt {
                extensions: Arc::clone(&extensions),
                instructions: OnceLock::new(),
                guest_instructions: OnceLock::new(),
            }),
            extensions,
            skill_tools: OnceLock::new(),
            next: OnceLock::new(),
        }
    }

    /// Keeps the skills list of `before` in the instructions if a turn was already sent it and
    /// each skill `before` had is still here with the same description.
    fn keeping_prompt_of(mut self, before: &BundleVersion) -> Self {
        let now = &self.extensions.skills;
        let same = |had: &ouro_hands::skills::Skill| {
            now.get(&had.name)
                .is_some_and(|skill| skill.prompt_line() == had.prompt_line())
        };
        let kept = &before.prompt;
        let sent = kept.instructions.get().or(kept.guest_instructions.get());
        if sent.is_some() && before.extensions.skills.list().all(same) {
            self.prompt = Arc::clone(kept);
        }
        self
    }

    /// The lines for skills the instructions don't list and no block of `told` names, under
    /// [`LATE_SKILLS`]. Empty when there are none.
    fn late_skills(&self, told: &[&str]) -> String {
        let listed = &self.prompt.extensions.skills;
        let late = self.extensions.skills.list();
        let late = late.filter(|skill| listed.get(&skill.name).is_none());
        let late: Vec<String> = late
            .map(|skill| neutralize_turn_context_tags(&skill.prompt_line()).into_owned())
            .filter(|line| {
                let whole = format!("\n{line}\n");
                !told.iter().any(|block| block.contains(&whole))
            })
            .collect();
        if late.is_empty() {
            return String::new();
        }
        format!("{LATE_SKILLS}\n{}", late.join("\n"))
    }

    fn latest(&self) -> &BundleVersion {
        let mut version = self;
        while let Some(next) = version.next.get() {
            version = next;
        }
        version
    }

    fn skill_tools(&self) -> Arc<SkillTools> {
        let tools = self
            .skill_tools
            .get_or_init(|| Arc::new(SkillTools::new(Arc::new(self.extensions.skills.clone()))));
        Arc::clone(tools)
    }

    fn discovery(&self, tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
        let agent = &self.bundle.agent;
        let mut catalog = ouro_hands::toolset::Hidden::new(tools, agent.front_tools.as_deref())
            .with_skills(self.skill_tools());
        for (name, job, needs) in [
            (
                "mail",
                "Send and receive email in the agent's mailbox.",
                "the mail service token and who the agent may write to",
            ),
            (
                "telegram",
                "Chat through a Telegram bot.",
                "a bot token from @BotFather",
            ),
            (
                "teams",
                "Chat on Microsoft Teams.",
                "a bot app ID, tenant ID, client secret and public HTTPS endpoint",
            ),
            (
                "imessage",
                "Exchange iMessage texts with Messages on a Mac.",
                "BlueBubbles with its Private API enabled and its password",
            ),
            (
                "a2a",
                "Exchange messages with other agents.",
                "a public HTTPS address for access from another machine",
            ),
            (
                "voice",
                "Make and receive phone calls.",
                "a Twilio number, account SID and token, an OpenAI key and a public HTTPS address",
            ),
        ] {
            let enabled = |id: &str| agent.senses.get(id).is_some_and(|s| s.enabled);
            let configured = enabled(name) || (name == "imessage" && enabled("bluebubbles"));
            let setup = (!configured).then(|| {
                format!(
                    "On a Mac, run `ouro connect {name} --agent {}`. You'll need {needs}.",
                    agent.name
                )
            });
            catalog.connector(name, job, setup.as_deref());
        }
        Arc::new(catalog)
    }

    /// [`instructions_for`] a turn at `trust`, then what the agent's skills are and when each is for.
    fn instructions(&self, instructions: &str, trust: Trust) -> &str {
        let prompt = &self.prompt;
        let kept = if trust.is_guest() {
            &prompt.guest_instructions
        } else {
            &prompt.instructions
        };
        let instructions = instructions_for(instructions, trust);
        kept.get_or_init(|| with_skills(&instructions, &prompt.extensions.skills))
    }

    /// `tools`, telling of the newest version's skills and plugins.
    fn live_tools(
        &self,
        tools: Arc<dyn ToolExecutor>,
        sink: &Arc<surface_usage::LedgerSink>,
        clock: &Arc<dyn Clock>,
    ) -> Arc<dyn ToolExecutor> {
        let version = self.latest();
        Arc::new(LiveSkills {
            tools,
            skills: version.skill_tools(),
            extensions: Arc::clone(&version.extensions),
            sink: Arc::clone(sink),
            clock: Arc::clone(clock),
        })
    }
}

/// The evidence of earlier turns that this turn's model will be sent, reading `history` at
/// `viewer`'s trust. A guest gets no higher trust's, a clean turn gets no history and nobody gets a
/// removed message, so what only those said has to be said again.
fn evidence_sent<'h>(req: &TurnRequest, viewer: Trust, history: &'h [Message]) -> Vec<&'h str> {
    let sent = |block: &str| recent_exchange::trust_of(block).is_some_and(|trust| trust <= viewer);
    history
        .iter()
        .filter(|m| !req.clean_context && m.removed.is_none())
        .filter_map(turn_context_of)
        .filter(|block| !viewer.is_guest() || sent(block))
        .collect()
}

/// `instructions`, then what each of `skills` is and when it is for.
fn with_skills(instructions: &str, skills: &ouro_hands::skills::SkillRegistry) -> String {
    let told = [instructions, &skills.for_prompt()].join("\n\n");
    told.trim_end().into()
}

/// The daemon's tools, with `list_skills`, `load_skill` and the plugins in `sense_status` answered
/// from the newest bundle version, so a skill added or edited while the daemon runs is listed and
/// loads from the next turn on. Each `load_skill` counts as a use of that skill in the usage
/// ledger; a name that is no skill counts as `unknown`, so no model-written text reaches it.
struct LiveSkills {
    tools: Arc<dyn ToolExecutor>,
    skills: Arc<SkillTools>,
    extensions: Arc<BundleExtensions>,
    sink: Arc<surface_usage::LedgerSink>,
    clock: Arc<dyn Clock>,
}

impl LiveSkills {
    fn serves(call: &ouro_core::ToolCall) -> bool {
        matches!(call.name.as_str(), "list_skills" | "load_skill")
    }

    /// Adds what is known now of the plugins to a tool's answer that tells of them.
    fn with_plugins(
        &self,
        tool: &str,
        ctx: &ToolContext,
        mut out: ouro_core::ToolOutcome,
    ) -> ouro_core::ToolOutcome {
        let (key, value) = match tool {
            "sense_status" if !ctx.trust.is_guest() => ("extensions", self.extensions.report()),
            "list_skills" => match self.extensions.plugin_problems() {
                none if none.is_empty() => return out,
                // A problem can name a plugin and where it is kept.
                hidden if ctx.trust.is_guest() => (
                    "plugin_problems",
                    json!(format!("{} found; the owner can see them", hidden.len())),
                ),
                problems => ("plugin_problems", json!(problems)),
            },
            _ => return out,
        };
        if let Ok(Value::Object(mut answer)) = serde_json::from_str(&out.content) {
            answer.insert(key.into(), value);
            out.content = Value::Object(answer).to_string();
        }
        out
    }

    fn answer(&self, call: &ouro_core::ToolCall, ctx: &ToolContext) -> ouro_core::ToolOutcome {
        let out = self.with_plugins(&call.name, ctx, self.skills.execute(call, ctx));
        if call.name == "load_skill" {
            let asked = call.input.get("name").and_then(Value::as_str).unwrap_or("");
            let skill = if self.extensions.skills.get(asked).is_some() {
                asked
            } else {
                "unknown"
            };
            self.sink.emit(
                TelemetryEvent::new("daemon", "surface_use", Level::Debug, self.clock.now_ms())
                    .attr("kind", "skill")
                    .attr("surface", skill)
                    .attr("ok", !out.is_error)
                    .attr("session_id", ctx.session_id.as_str()),
            );
        }
        out
    }
}

impl ToolExecutor for LiveSkills {
    fn descriptors(&self) -> Vec<ouro_core::ToolDescriptor> {
        self.tools.descriptors()
    }

    fn execute(&self, call: &ouro_core::ToolCall, ctx: &ToolContext) -> ouro_core::ToolOutcome {
        if Self::serves(call) {
            return self.answer(call, ctx);
        }
        self.with_plugins(&call.name, ctx, self.tools.execute(call, ctx))
    }

    fn execute_cancellable(
        &self,
        call: &ouro_core::ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ouro_core::ToolOutcome {
        if Self::serves(call) {
            return self.answer(call, ctx);
        }
        let out = self.tools.execute_cancellable(call, ctx, cancel);
        self.with_plugins(&call.name, ctx, out)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

/// The sense a turn came in on, as its turn context and its hooks name it.
fn turn_sense(req: &TurnRequest) -> &str {
    req.transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))
        .unwrap_or("cli")
}

/// Notes waiting when this turn opened precede its first message. Their IDs stay
/// there across an approval, even though the resumed turn has a fresh mailbox.
fn account_idle_notes(cancel: &CancelToken, before: &[Message]) {
    for item in before.iter().rev() {
        if item.proactive_outbound {
            // The opening drain may have appended a send also queued as live guidance.
            if let Some(id) = item.id.as_deref() {
                cancel.read_note(id);
            }
            continue;
        }
        let Some(id) = item.id.as_deref().filter(|id| id.starts_with("note:")) else {
            break;
        };
        if item.removed.is_none() {
            cancel.read_note(id);
        }
    }
}

/// Who holds a turn's [`CancelToken`], its mailbox: the holder steers the turn and settles the
/// guidance it never saw.
enum TurnMailbox {
    /// The daemon makes the token and lists the turn while it runs, so [`Daemon::steer_turn`]
    /// reaches it; guidance it never saw is reported as `steer_undelivered` and counted in
    /// [`TurnReport::undelivered_guidance`].
    Own {
        transport: String,
        attempt: Option<u32>,
        cancel: CancelToken,
    },
    /// The caller's token (the sense host's, an ACP client's): steering the turn, and guidance
    /// still on the token when it returns, are the caller's.
    Caller(CancelToken),
}

impl TurnMailbox {
    /// The daemon's own mailbox for a turn that arrived through `req.transport`, else `default`.
    fn own(req: &TurnRequest, default: &str, attempt: Option<u32>) -> Self {
        let transport = req
            .transport
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(default);
        Self::Own {
            transport: transport.to_string(),
            attempt,
            cancel: CancelToken::new(),
        }
    }

    /// Marks that a step of getting the caller's turn ready has ended. Nobody watches the daemon's
    /// own.
    fn beat(&self) {
        if let Self::Caller(cancel) = self {
            cancel.beat();
        }
    }

    fn cancel_token(&self) -> &CancelToken {
        match self {
            Self::Own { cancel, .. } | Self::Caller(cancel) => cancel,
        }
    }
}

/// A turn running on a token the daemon made.
pub(crate) struct OwnTurn {
    inbound_key: Option<String>,
    token: CancelToken,
    transport: String,
    attempt: Option<u32>,
    started_ms: u64,
}

/// Keeps a daemon-run turn listed for steering until it is settled or dropped.
struct OwnTurnListing<'d> {
    daemon: &'d Daemon,
    session: String,
    token: CancelToken,
    settled: bool,
}

impl OwnTurnListing<'_> {
    /// Takes the turn off the list, then counts the guidance it never saw: [`Daemon::steer_turn`]
    /// queues guidance only while the turn is listed, so nothing joins it after this.
    fn settle(&mut self) -> u32 {
        self.close().0
    }

    fn close(&mut self) -> (u32, ouro_core::SteerNotes) {
        if std::mem::replace(&mut self.settled, true) {
            return Default::default();
        }
        self.daemon.steering.own().remove(&self.session);
        let (missed, notes) = self.token.take_unread();
        if missed > 0 {
            self.daemon.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "steer_undelivered",
                    Level::Warn,
                    self.daemon.clock.now_ms(),
                )
                .attr("session_id", self.session.as_str())
                .attr("count", missed),
            );
        }
        (u32::try_from(missed).unwrap_or(u32::MAX), notes)
    }
}

impl Drop for OwnTurnListing<'_> {
    fn drop(&mut self) {
        self.settle();
    }
}

type PluginFetcher = Arc<dyn Fn(&Path, &[String]) -> std::result::Result<(), String> + Send + Sync>;

/// Counts a turn until it is settled, however it ends.
struct Unsettled<'a>(&'a AtomicUsize);

impl<'a> Unsettled<'a> {
    fn one_more(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Unsettled<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Daemon {
    /// The bundle versions the daemon has run on, oldest first; [`Daemon::bundle`] is the
    /// newest.
    versions: Arc<BundleVersion>,
    /// Notices edits to the bundle's files between turns ([`Daemon::refresh_bundle`]).
    watcher: Arc<Mutex<BundleWatcher>>,
    workspace_root: PathBuf,
    /// The home folder whose copy of Desk this daemon uses ([`Self::with_desk`]).
    desk_home: Option<PathBuf>,
    /// Where Desk's work starter keeps what it knows, if one runs on this machine.
    work_home: Option<PathBuf>,
    /// The desks that a starter served lately, as of the last look at the cards' steps.
    starters: Mutex<heart::Starters>,
    /// The cards something here was on at that look, for the agent's other copies.
    on_cards: Mutex<Vec<String>>,
    /// Downloads plugins; tests put their own here. A download that runs holds a second count.
    plugin_fetcher: PluginFetcher,
    /// [`STATIC_INSTRUCTIONS`], [`PSYCHE`], and how to use Desk when the agent has its tools.
    instructions: Arc<str>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    sink: Arc<surface_usage::LedgerSink>,
    /// Probed lazily on first tool/doctor use so cold daemon boot stays fast.
    sandbox: OnceLock<Arc<Sandbox>>,
    credentials: Arc<CredentialManager>,
    mcp_tools: Arc<McpClientTools>,
    /// The agent's last word in each room, as the `friends` server was told.
    last_words: friends_living::LastWords,
    /// Optional caller-supplied override replacing the full built-in toolset (e.g. unit tests).
    custom_tools: Option<Arc<dyn ToolExecutor>>,
    /// Extra tool executors (such as MCP client tools) composed alongside built-in tools.
    extra_tools: Vec<Arc<dyn ToolExecutor>>,
    /// The home folder of the person whose Messages this Mac may have; `None` off a Mac.
    messages_home: Option<PathBuf>,
    /// How long a chat's turn that has said nothing yet waits for its reads.
    looks_soon: std::time::Duration,
    /// How long one more read is waited for once that is used up, or once they write again.
    looks_quick: std::time::Duration,
    lets_go_after: std::time::Duration,
    /// Whether a [`BackgroundScheduler`] of this process wakes its sessions.
    wakes: Arc<AtomicBool>,
    commands_apart: Arc<CommandsApart>,
    policy: PolicyEngine,
    /// Lazily opened so pure read operations (`inspect`, `status`, `doctor`) never create `state/`.
    state: OnceLock<Arc<SharedState>>,
    background: BackgroundLedger,
    /// This machine's id; asked for once the state opens unless given.
    machine: Option<String>,
    on_trial: Option<ouro_arc::OnTrial>,
    copies: hands::tools::CopiesSlot,
    /// Serializes cold initialization of [`Self::state`] (and cold [`Self::open_arc_readonly`]
    /// checks) so concurrent callers inside one daemon open a single shared SQLite connection.
    state_init: Mutex<()>,
    /// Whether old asks are being put on cards ([`heart::asks_to_cards`]).
    old_asks_going: Arc<AtomicBool>,
    /// Live `ouro-sense-host::Host` attached when the daemon serves out-of-process sense plugins.
    sense_host: Arc<Mutex<Option<Host>>>,
    /// Per-session serialization locks across CLI, Control API, Sense Host, MCP, ACP, and Scheduler.
    session_locks: SessionLocks,
    /// Habit workers, from admission through saving their receipt and heartbeat followup.
    habit_runs: Mutex<BTreeMap<String, &'static str>>,
    /// Due habits the scheduler has held back while a person's turn got ready, until they ran, and
    /// since when.
    habits_after_person: Mutex<BTreeMap<String, u64>>,
    scheduler_tick_ms: AtomicU64,
    version_holder: version_notice::Holder,
    /// When [`heart::monitors::scan`] first ran.
    first_scan_ms: OnceLock<u64>,
    /// The turns running now, and how to steer one: [`Daemon::steer_turn`] and the
    /// `steer_session` tool share it.
    steering: Arc<Steering>,
    /// Per-lane executors for work the daemon starts on its own (`run_habit_now` inside a
    /// turn): installed by the control server, or adopted from the first live turn.
    lanes: Arc<Mutex<Option<LaneExecutorRegistry>>>,
    /// The lanes a turn starts on now. A lane edit replaces it between turns
    /// ([`Self::apply_lane_edit`]); a running turn keeps the model and executor it started on.
    live_lanes: Arc<Mutex<Arc<providers::LiveLanes>>>,
    /// How the daemon's own lane looked up its credential (`--allow-env`), so a lane built later
    /// looks its credential up the same way. It never keeps an inline secret.
    lane_lookup: Mutex<Option<CredentialLookup>>,
    /// The lanes that started on an executor this daemon was handed.
    handed_lanes: std::sync::OnceLock<Vec<LaneName>>,
    /// Shared runner slot populated once `SharedState` initializes (uses `Weak` to avoid cycles).
    habit_runner_slot: HabitRunnerSlot,
    /// What a minder outside goes by when this daemon is slow to answer.
    progress: heart::progress::Progress,
    /// Whether this process is the agent's daemon. A command that runs one turn itself isn't.
    serves: AtomicBool,
    foreground: Option<Arc<interruptions::Foreground>>,
    /// Cancelled once the daemon starts to stop, so a turn waiting to start ends its wait.
    stopping: CancelToken,
    /// Cancelled once the daemon is about to be replaced ([`Self::let_turns_go`]).
    leaving: CancelToken,
    /// How many turns of its own (not the sense host's), and approved calls that go on without one,
    /// the daemon has taken and not yet settled in the journal. A turn's listing ends before that.
    unsettled: AtomicUsize,
    /// How often each sense was restarted for being silent, when it last was, and whether the agent
    /// was told.
    silent_restarts: Mutex<HashMap<String, (u32, u64, bool)>>,
    /// Whether stderr is a log ([`Self::log_provider_events`]).
    logs_providers: Arc<AtomicBool>,
    /// The running turns whose process wasn't gone for certain when [`Self::interrupted_turns`]
    /// last looked, each with its session. `None` until it first does.
    in_doubt: Mutex<Option<BTreeMap<String, Value>>>,
    /// Held while the one task that wakes the agent for failed messages is made, listed or settled.
    unanswered_wake: Mutex<waiting::UnansweredWake>,
    #[cfg(windows)]
    foreground_exits: ouro_sandbox::ForegroundExits,
    #[cfg(windows)]
    observe_commands: AtomicBool,
    /// The later releases of the lanes' models their providers last listed ([Self::check_for_newer_models]).
    newer_models: Mutex<Vec<models::Newer>>,
    /// The desk's cards, parsed once for all the turns that look through them.
    shelf: Shelf,
}

pub(crate) use ouro_arc::session_file_stem as sanitize;

/// Per-session turn locks, shared by every path that reads or writes a session's history.
pub type SessionLocks = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

/// The lock that serializes everything touching `session`'s history.
pub(crate) fn lock_for_session(locks: &SessionLocks, session: &str) -> Arc<Mutex<()>> {
    let mut map = locks.lock().unwrap_or_else(PoisonError::into_inner);
    let lock = map.entry(session.to_string()).or_default();
    // It holds no data, so a turn that panicked just let go of it.
    lock.clear_poison();
    Arc::clone(lock)
}

/// Runs a turn whose panic is that turn's failure alone.
fn alone(turn: impl FnOnce() -> Result<TurnReport>) -> Result<TurnReport> {
    let ran = ouro_core::panics::catch(turn);
    ran.unwrap_or_else(|said| Err(DaemonError::TurnPanicked(said)))
}

/// Where `session`'s history lives in the bundle at `bundle_root`.
pub(crate) fn session_history_path(bundle_root: &Path, session: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("sessions")
        .join(format!("{}.history.json", sanitize(session)))
}

/// Where the [`Measure`] of `session`'s last request that held the whole chat is kept, for the
/// next turn's trim (docs/design/context.md).
pub(crate) fn session_usage_path(bundle_root: &Path, session: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("session-usage")
        .join(format!("{}.json", sanitize(session)))
}

/// Where the canonical id of the session saved under file name `name` is kept, when the file
/// name alone doesn't spell it (see [`sanitize`]). The records live in their own folder, so
/// nothing that reads `state/sessions/` meets a file that isn't a history or a transcript.
fn session_id_record_path(bundle_root: &Path, name: &str) -> PathBuf {
    bundle_root
        .join("state")
        .join("session-ids")
        .join(format!("{name}.json"))
}

static NEXT_TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_temp_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let seq = NEXT_TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".to_string());
    path.with_file_name(format!(".{stem}.{pid}.{seq}.tmp"))
}

#[cfg(test)]
type BeforeFencedCommitHook = Box<dyn FnMut(&str)>;

#[cfg(test)]
type BeforeTurnCompletionHook = Box<dyn FnOnce(&str)>;

#[cfg(test)]
type BeforeOrdinarySaveHook = Box<dyn FnMut(&str, u64) -> bool>;

#[cfg(test)]
type BeforeFinalSaveHook = Box<dyn FnOnce(&str)>;

#[cfg(test)]
type AfterHistoryCheckpointHook = Box<dyn FnOnce(&str)>;

#[cfg(test)]
std::thread_local! {
    static TEST_STOP_AFTER_REFUSAL_RETIRE: Cell<bool> = const { Cell::new(false) };
    static TEST_FAIL_NEXT_HISTORY_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_FAIL_NEXT_HISTORY_READ_BUSY: Cell<bool> = const { Cell::new(false) };
    static TEST_BEFORE_TURN_COMPLETION: std::cell::RefCell<Option<BeforeTurnCompletionHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_FENCED_HISTORY_COMMIT: std::cell::RefCell<Option<BeforeFencedCommitHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_ORDINARY_HISTORY_SAVE: std::cell::RefCell<Option<BeforeOrdinarySaveHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_BEFORE_FINAL_HISTORY_SAVE: std::cell::RefCell<Option<BeforeFinalSaveHook>> =
        const { std::cell::RefCell::new(None) };
    static TEST_AFTER_HISTORY_CHECKPOINT: std::cell::RefCell<Option<AfterHistoryCheckpointHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn take_test_fail_next_history_write() -> bool {
    TEST_FAIL_NEXT_HISTORY_WRITE.with(|cell| cell.replace(false))
}

#[cfg(test)]
fn run_test_before_fenced_history_commit(session: &str) {
    let hook = TEST_BEFORE_FENCED_HISTORY_COMMIT.with(|cell| cell.borrow_mut().take());
    if let Some(mut cb) = hook {
        cb(session);
    }
}

#[cfg(test)]
fn run_test_before_turn_completion(key: &str) {
    let hook = TEST_BEFORE_TURN_COMPLETION.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook(key);
    }
}

#[cfg(test)]
fn run_test_before_ordinary_history_save(session: &str, expected_generation: u64) {
    let hook = TEST_BEFORE_ORDINARY_HISTORY_SAVE.with(|cell| cell.borrow_mut().take());
    if let Some(mut cb) = hook {
        let keep = cb(session, expected_generation);
        if keep {
            TEST_BEFORE_ORDINARY_HISTORY_SAVE.with(|cell| {
                *cell.borrow_mut() = Some(cb);
            });
        }
    }
}

#[cfg(test)]
fn run_test_before_final_history_save(session: &str) {
    let hook = TEST_BEFORE_FINAL_HISTORY_SAVE.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook(session);
    }
}

#[cfg(test)]
fn run_test_after_history_checkpoint(session: &str) {
    let hook = TEST_AFTER_HISTORY_CHECKPOINT.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook(session);
    }
}

/// Records `session`'s own id in `state/session-ids/` when its history's file name is a hashed
/// stand-in, so listing can give the id back and an id read off a file name resolves to it. A
/// session whose id is its file name needs no record.
fn record_session_id(bundle_root: &Path, session: &str) -> std::result::Result<(), String> {
    let name = sanitize(session);
    if name == session {
        return Ok(());
    }
    let path = session_id_record_path(bundle_root, &name);
    let _writer =
        ouro_arc::history_writer(&bundle_root.join("state")).map_err(|e| e.to_string())?;
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = json!({"session_id": session}).to_string();
    let tmp = unique_temp_path(&path);
    if let Err(e) = std::fs::write(&tmp, text) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// The one session `session` is kept under in `bundle`.
pub(crate) fn canonical_session<'s>(bundle: &Path, session: &'s str) -> Cow<'s, str> {
    recorded_session_id(bundle, session).map_or(Cow::Borrowed(session), Cow::Owned)
}

/// The canonical id of the session saved under file name `name`: the id recorded for it, when
/// `name` is a hashed stand-in for one; otherwise `None`, and `name` is the id itself.
pub(crate) fn recorded_session_id(bundle_root: &Path, name: &str) -> Option<String> {
    // A stand-in is itself a plain file name ending in `-` and 8 lowercase hex digits.
    if sanitize(name) != name {
        return None;
    }
    let suffix = name.len().checked_sub(9).and_then(|at| name.get(at..))?;
    let hex = suffix.strip_prefix('-')?;
    if !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let text = std::fs::read_to_string(session_id_record_path(bundle_root, name)).ok()?;
    let id = serde_json::from_str::<Value>(&text)
        .ok()?
        .get("session_id")?
        .as_str()?
        .to_string();
    (id != name && sanitize(&id) == name).then_some(id)
}

/// Reads a session's history; a missing file is an empty history. The error names what went
/// wrong, not the path, which the caller adds.
pub(crate) fn read_session_history(path: &Path) -> std::result::Result<Vec<Message>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// Reads an on-disk session history file when present, returning `Ok(None)` when missing so
/// legacy reconciliation can distinguish a missing disk file from an existing empty/corrupt file.
fn read_session_history_if_exists(
    path: &Path,
) -> std::result::Result<Option<Vec<Message>>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Atomically writes pre-serialized session history JSON to `path` via a unique temporary file
/// (PID + monotonic sequence number), removing the temp file on any write or rename error.
pub(crate) fn write_session_history_raw(
    path: &Path,
    text: &str,
) -> std::result::Result<(), String> {
    let state = path
        .parent()
        .and_then(Path::parent)
        .ok_or("missing session directory")?;
    let _writer = ouro_arc::history_writer(state).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        ouro_core::private_files::create_dir(dir).map_err(|e| e.to_string())?;
    }
    #[cfg(test)]
    if take_test_fail_next_history_write() {
        return Err("simulated session history write failure".to_string());
    }
    let tmp = unique_temp_path(path);
    ouro_arc::with_hidden_history(state, text, |hidden| {
        if let Err(e) = ouro_core::private_files::write(&tmp, hidden) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    })
    .map_err(|e| e.to_string())?
}

/// Replaces a session's history in one step (a unique temporary file renamed over it). The error
/// names what went wrong, not the path, which the caller adds.
#[cfg(test)]
pub(crate) fn write_session_history(
    path: &Path,
    history: &[Message],
) -> std::result::Result<(), String> {
    let text = serde_json::to_string(history).map_err(|e| e.to_string())?;
    write_session_history_raw(path, &text)
}

pub(crate) fn format_trust(trust: Trust) -> &'static str {
    match trust {
        Trust::Stranger => "Stranger",
        Trust::Acquaintance => "Acquaintance",
        Trust::Friend => "Friend",
        Trust::Own => "Own (your own work)",
        Trust::Family => "Family",
    }
}

/// A UTC timestamp, `YYYY-MM-DDTHH:MM:SSZ`.
pub use ouro_arc::format_iso8601_utc as format_utc_iso8601;

pub(crate) fn append_volatile_block(system: &mut Vec<SystemBlock>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = system.last_mut()
        && last.cache_control.is_none()
    {
        if !last.text.is_empty() {
            last.text.push('\n');
        }
        last.text.push_str(text);
        return;
    }
    system.push(SystemBlock::plain(text));
}

/// Adds `line` to `text` on a line of its own; an empty `line` adds nothing.
fn push_line(text: &mut String, line: &str) {
    if line.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

/// Whether a turn that ended so has done its work, or goes on once its approval is decided.
fn answered_or_waits(outcome: &TurnOutcome) -> bool {
    matches!(
        outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::AwaitingApproval(_)
    )
}

/// What a message says, without the `<turn_context>` evidence, the news, the second look and the
/// marks on outside words the harness put in a user turn.
fn spoken_text(message: &Message) -> String {
    let said = marked_text(message);
    match message.role {
        Role::User => ouro_core::outside::shown(&said),
        _ => said,
    }
}

/// [`spoken_text`] with the marks on outside words, for a model to read.
fn marked_text(message: &Message) -> String {
    let skip = usize::from(turn_context_of(message).is_some());
    message
        .content
        .iter()
        .skip(skip)
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .filter(|text| {
            !text.starts_with(ouro_mind::now::NEWS_PREFIX) && !ouro_core::waiting::is_look(text)
        })
        .collect::<Vec<_>>()
        // Each of a user turn's blocks is a message of its own.
        .join(if message.role == Role::User { "\n" } else { "" })
}

fn counts(diagnostics: &[Diagnostic]) -> Value {
    let n = |sev| diagnostics.iter().filter(|d| d.severity == sev).count();
    json!({"error": n(Severity::Error), "warning": n(Severity::Warning), "info": n(Severity::Info)})
}

/// The largest attachment a session keeps (the providers' own limit for a document).
const MAX_SESSION_MEDIA_BYTES: u64 = 32 * 1024 * 1024;
/// How much base64 a request's images may add up to.
/// 24 MB: Claude 2026-12-23, below what Copilot takes with room for the text; measured: a step
/// with 31.5 MB of images passed and the next, with 33.1 MB, was refused.
const MAX_REQUEST_IMAGE_BYTES: usize = 24_000_000;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Stores the bytes of one inline `data:` handle under `state/session-media/`, returning the
/// handle that names them and their type. The bytes must decode, be non-empty, fit
/// [`MAX_SESSION_MEDIA_BYTES`] and look like the type they claim.
fn store_session_media(
    bundle_root: &Path,
    handle: &str,
    mime_type: &str,
) -> std::result::Result<(String, String), String> {
    let (url_mime, data) = handle
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .and_then(|(meta, data)| meta.strip_suffix(";base64").map(|mime| (mime, data)))
        .ok_or_else(|| "not a base64 data: URL".to_string())?;
    let mime = if url_mime.is_empty() {
        mime_type
    } else {
        url_mime
    };
    let bytes = B64
        .decode(data.trim())
        .map_err(|e| format!("invalid base64: {e}"))?;
    if bytes.is_empty() {
        return Err("empty".into());
    }
    if bytes.len() as u64 > MAX_SESSION_MEDIA_BYTES {
        return Err(format!("larger than {MAX_SESSION_MEDIA_BYTES} bytes"));
    }
    if !magic_matches(mime, &bytes) {
        return Err(format!("the bytes are not {mime}"));
    }
    let digest = sha256_hex(&bytes);
    let path = session_media_path(bundle_root, &digest);
    if !path.is_file() {
        if let Some(dir) = path.parent() {
            ouro_core::private_files::create_dir(dir).map_err(|e| format!("cannot store: {e}"))?;
        }
        let tmp = path.with_extension(format!("tmp-{}", random_hex(&OsRng, 4)));
        ouro_core::private_files::write(&tmp, &bytes).map_err(|e| format!("cannot store: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("cannot store: {e}"))?;
    }
    Ok((format!("{SESSION_MEDIA_SCHEME}{digest}"), mime.to_string()))
}

/// Loaded session history paired with its authoritative SQLite row generation (`0` when no
/// authoritative SQLite row exists yet; `>= 1` for an authoritative SQLite `runtime_blobs` row).
pub(crate) struct LoadedHistory {
    pub(crate) messages: Vec<Message>,
    pub(crate) generation: u64,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryLoadError {
    #[error("{0}")]
    Stopped(ArcError),
    #[error("history store is busy: {0}")]
    Busy(ArcError),
    #[error("{0}")]
    Other(String),
}

impl From<ArcError> for HistoryLoadError {
    fn from(error: ArcError) -> Self {
        if matches!(error, ArcError::ReadStopped { .. }) {
            Self::Stopped(error)
        } else if error.is_busy() {
            Self::Busy(error)
        } else {
            Self::Other(error.to_string())
        }
    }
}

impl From<String> for HistoryLoadError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<HistoryLoadError> for String {
    fn from(error: HistoryLoadError) -> Self {
        error.to_string()
    }
}

fn history_load_error(path: PathBuf, error: HistoryLoadError) -> DaemonError {
    match error {
        HistoryLoadError::Stopped(error) => DaemonError::Arc(error),
        HistoryLoadError::Busy(error) => DaemonError::HistoryBusy {
            path,
            detail: error.to_string(),
        },
        HistoryLoadError::Other(detail) => DaemonError::History { path, detail },
    }
}

/// Loads authoritative session history from SQLite (`runtime_blobs`) FIRST, together with its
/// monotonic SQLite generation (`0` when no SQLite row exists yet).
///
/// - If SQLite holds an `authoritative = 1` row, SQLite is strictly authoritative: the on-disk
///   JSON mirror is never read and can never override SQLite.
/// - If SQLite holds a pre-v7 legacy `authoritative = 0` row, performs one-time ordered prefix
///   reconciliation against disk JSON, promoting equal or strictly extended history atomically via
///   CAS to `authoritative = 1`, and fails closed without mutating SQLite or disk on divergence.
/// - If SQLite has no row yet, falls back to reading the on-disk JSON file at generation `0`.
///
/// A chat with a peer that changed its key goes on from what was said under the key before.
pub(crate) fn load_session_history_authoritative(
    arc: &ArcStore,
    session: &str,
    bundle_root: &Path,
) -> std::result::Result<LoadedHistory, HistoryLoadError> {
    session_history(arc, session, bundle_root, HistoryAccess::Reconcile)
}

#[derive(Clone, Copy)]
enum HistoryAccess<'a> {
    Inspect(&'a Path),
    Reconcile,
}

fn session_history(
    arc: &ArcStore,
    session: &str,
    bundle_root: &Path,
    access: HistoryAccess<'_>,
) -> std::result::Result<LoadedHistory, HistoryLoadError> {
    let load = |id: &str| match access {
        HistoryAccess::Inspect(path) if id == session => load_own_history(arc, id, path, access),
        _ => load_own_history(arc, id, &session_history_path(bundle_root, id), access),
    };
    let mut loaded = load(session)?;
    if loaded.generation == 0 && loaded.messages.is_empty() {
        for past in past_sessions(bundle_root, session) {
            loaded.messages = load(&past)?.messages;
            // A call still waiting for its approval is settled in the chat it was made in.
            loaded
                .messages
                .pop_if(|m| m.role == Role::Assistant && m.has_tool_use());
            if !loaded.messages.is_empty() {
                break;
            }
        }
    }
    Ok(loaded)
}

/// The sessions the chat `session` ran in while its peer signed with earlier keys, newest first.
pub(crate) fn past_sessions(bundle_root: &Path, session: &str) -> Vec<String> {
    let Some(did) = session.strip_prefix("a2a:") else {
        return Vec::new();
    };
    let past = ouro_sense_sdk::past_dids(&bundle_root.join("friends"), did);
    past.iter().map(|did| format!("a2a:{did}")).collect()
}

/// [`load_session_history_authoritative`] for what `session` itself holds.
fn load_own_history(
    arc: &ArcStore,
    session: &str,
    path: &Path,
    access: HistoryAccess<'_>,
) -> std::result::Result<LoadedHistory, HistoryLoadError> {
    const MAX_RECONCILE_ATTEMPTS: usize = 8;
    for _ in 0..MAX_RECONCILE_ATTEMPTS {
        let Some(stored) = arc
            .session_history_blob_with_generation(session)
            .map_err(HistoryLoadError::from)?
        else {
            let messages = read_session_history(path)?;
            return Ok(LoadedHistory {
                messages,
                generation: 0,
            });
        };
        let sqlite_msgs: Vec<Message> =
            serde_json::from_str(&stored.body).map_err(|e| e.to_string())?;
        if stored.authoritative {
            return Ok(LoadedHistory {
                messages: sqlite_msgs,
                generation: stored.generation,
            });
        }
        let disk_opt = read_session_history_if_exists(path).map_err(|err| {
            format!(
                "cannot reconcile legacy SQLite session history for `{session}` because \
                 on-disk history is unreadable: {err}"
            )
        })?;
        let (winning_msgs, winning_json, update_disk_mirror) = match disk_opt {
            None => (sqlite_msgs, stored.body, true),
            Some(disk_msgs) if disk_msgs == sqlite_msgs => (sqlite_msgs, stored.body, false),
            Some(disk_msgs)
                if disk_msgs.len() > sqlite_msgs.len() && disk_msgs.starts_with(&sqlite_msgs) =>
            {
                let json = serde_json::to_string(&disk_msgs).map_err(|e| e.to_string())?;
                (disk_msgs, json, false)
            }
            Some(disk_msgs)
                if sqlite_msgs.len() > disk_msgs.len() && sqlite_msgs.starts_with(&disk_msgs) =>
            {
                (sqlite_msgs, stored.body, true)
            }
            Some(disk_msgs) => {
                return Err(format!(
                    "divergent legacy SQLite ({} message(s)) and disk ({} message(s)) \
                     session history for `{session}`; manual reconciliation required",
                    sqlite_msgs.len(),
                    disk_msgs.len()
                )
                .into());
            }
        };
        if matches!(access, HistoryAccess::Inspect(_)) {
            return Ok(LoadedHistory {
                messages: winning_msgs,
                generation: stored.generation,
            });
        }
        if let Some(new_gen) =
            arc.reconcile_legacy_session_history_cas(session, &winning_json, stored.generation)?
        {
            if update_disk_mirror {
                let _ = write_session_history_raw(path, &winning_json);
            }
            return Ok(LoadedHistory {
                messages: winning_msgs,
                generation: new_gen,
            });
        }
    }
    Err(format!(
        "failed to reconcile legacy session history for `{session}` after concurrent updates"
    )
    .into())
}

fn best_effort_write_session_history_mirror(
    path: &Path,
    raw: &str,
    session: &str,
    sink: &dyn TelemetrySink,
    clock: &dyn Clock,
) {
    if let Err(error) = write_session_history_raw(path, raw) {
        sink.emit(
            TelemetryEvent::new(
                "daemon",
                "history_mirror_write_failed",
                Level::Warn,
                clock.now_ms(),
            )
            .attr("session_id", session)
            .attr("error", error.as_str()),
        );
    }
}

/// Writes a session's history with every inline image stored under `state/session-media/` and
/// named by handle, reporting each image that couldn't be kept (`session_media_dropped`).
/// Commits authoritative history JSON to SQLite (`runtime_blobs`) FIRST under strict
/// expected-generation CAS (`expected_generation`), then updates the best-effort on-disk JSON
/// mirror only after SQLite commits. Returns the new committed SQLite generation, or fails with
/// an explicit stale-history error while writing ZERO bytes to SQLite and disk if another writer
/// advanced history concurrently.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_session_history_cas(
    arc: &ArcStore,
    bundle_root: &Path,
    path: &Path,
    history: &[Message],
    session: &str,
    expected_generation: u64,
    told_version: Option<&str>,
    sink: &dyn TelemetrySink,
    clock: &dyn Clock,
) -> std::result::Result<u64, SessionHistoryWriteError> {
    let compacted = prepare_media_compacted_history(bundle_root, history, session, sink, clock);
    let text = serde_json::to_string(compacted.as_ref())
        .map_err(|e| SessionHistoryWriteError::Other(e.to_string()))?;
    #[cfg(test)]
    if take_test_fail_next_history_write() {
        return Err(SessionHistoryWriteError::Other(
            "simulated session history write failure".to_string(),
        ));
    }
    #[cfg(test)]
    run_test_before_ordinary_history_save(session, expected_generation);
    let Some(new_gen) = arc.put_session_history_with_version_cas(
        session,
        &text,
        expected_generation,
        told_version,
    )?
    else {
        sink.emit(
            TelemetryEvent::new(
                "daemon",
                "history_save_stale_conflict",
                Level::Warn,
                clock.now_ms(),
            )
            .attr("session_id", session)
            .attr("expected_generation", expected_generation),
        );
        return Err(SessionHistoryWriteError::Other(format!(
            "stale session history generation {expected_generation} for `{session}`; \
             another writer advanced history concurrently"
        )));
    };
    best_effort_write_session_history_mirror(path, &text, session, sink, clock);
    record_session_id_logged(bundle_root, session, sink, clock);
    Ok(new_gen)
}

fn record_session_id_logged(
    bundle_root: &Path,
    session: &str,
    sink: &dyn TelemetrySink,
    clock: &dyn Clock,
) {
    if let Err(error) = record_session_id(bundle_root, session) {
        sink.emit(
            TelemetryEvent::new(
                "daemon",
                "session_id_record_failed",
                Level::Warn,
                clock.now_ms(),
            )
            .attr("session_id", session)
            .attr("error", error),
        );
    }
}

fn prepare_media_compacted_history<'a>(
    bundle_root: &Path,
    history: &'a [Message],
    session: &str,
    sink: &dyn TelemetrySink,
    clock: &dyn Clock,
) -> Cow<'a, [Message]> {
    let mut handles = history.iter().flat_map(Message::media_handles);
    if !handles.any(|handle| handle.starts_with("data:")) {
        return Cow::Borrowed(history);
    }
    let mut dropped = Vec::new();
    let mut saved = history.to_vec();
    for block in saved.iter_mut().flat_map(Message::media_blocks_mut) {
        if let ContentBlock::Media {
            handle, mime_type, ..
        } = block
            && handle.starts_with("data:")
        {
            match store_session_media(bundle_root, handle, mime_type) {
                Ok(stored) => (*handle, *mime_type) = stored,
                Err(reason) => {
                    *block = ContentBlock::text(format!("[image not kept: {reason}]"));
                    dropped.push(reason);
                }
            }
        }
    }
    for reason in dropped {
        sink.emit(
            TelemetryEvent::new(
                "daemon",
                "session_media_dropped",
                Level::Warn,
                clock.now_ms(),
            )
            .attr("session_id", session)
            .attr("reason", reason),
        );
    }
    Cow::Owned(saved)
}

/// Reads one saved image back for a request: the handle must name a stored file whose bytes
/// still match its digest and type.
fn load_session_media(
    bundle_root: &Path,
    handle: &str,
    mime_type: &str,
) -> std::result::Result<String, &'static str> {
    let digest = handle
        .strip_prefix(SESSION_MEDIA_SCHEME)
        .filter(|d| d.len() == 64 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("bad_handle")?;
    let bytes = read_vlm_image_bytes(
        &session_media_path(bundle_root, digest),
        mime_type,
        MAX_SESSION_MEDIA_BYTES,
    )?;
    if sha256_hex(&bytes) != digest {
        return Err("digest_mismatch");
    }
    Ok(B64.encode(&bytes))
}

/// Sends requests whose history names saved images by handle: each `session-media:` handle
/// goes out as a `data:` URL again, read and checked just for the request. An image that can't
/// be read becomes a short note and is reported once per turn (`session_media_unavailable`), so
/// the request still goes out.
///
/// The oldest images give way when together they outgrow a request, and more do when the
/// provider still refuses its size, each leaving a note that says how to see it again. No message
/// is dropped for an image: the caller hears of an overflow only once no inline image is left.
pub(crate) struct SessionMediaExecutor<'a> {
    inner: &'a dyn ModelExecutor,
    bundle_root: &'a Path,
    sink: &'a dyn TelemetrySink,
    clock: &'a dyn Clock,
    loaded: Mutex<HashMap<String, std::result::Result<String, &'static str>>>,
    /// The most image bytes a request carries, lowered to what a refusing provider then took.
    image_bytes: AtomicUsize,
    /// The messages of the last request with pictures the provider refused for what it holds, as
    /// they went out. An overflow leaves out more than a fresh cut to `image_bytes` would tell.
    refused: Mutex<Vec<Message>>,
    context: ouro_mind::bundle::ContextSettings,
    /// What the latest request may measure before its chat is cut, and what it measured: as
    /// estimated, then as the provider counted it.
    size: Arc<Mutex<Option<(usize, usize)>>>,
}

impl<'a> SessionMediaExecutor<'a> {
    pub(crate) fn new(
        inner: &'a dyn ModelExecutor,
        bundle_root: &'a Path,
        sink: &'a dyn TelemetrySink,
        clock: &'a dyn Clock,
        context: ouro_mind::bundle::ContextSettings,
    ) -> Self {
        Self {
            inner,
            bundle_root,
            sink,
            clock,
            loaded: Mutex::new(HashMap::new()),
            image_bytes: AtomicUsize::new(MAX_REQUEST_IMAGE_BYTES),
            refused: Mutex::default(),
            context,
            size: Arc::default(),
        }
    }

    /// Notes what `request`, which `stream` answers, leaves of the chat's room. Another model may
    /// have answered, and either may get the next request, so the smaller one's room counts.
    fn measured(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
        stream: ModelStream,
    ) -> ModelStream {
        let fixed = request_overhead_tokens(&request.system, &request.tools);
        let (reply, context) = (request.max_tokens, self.context.clone());
        let limit = move |model: &str| {
            context_budget(model, reply, &context)
                .with_fixed(fixed)
                .trims_past()
        };
        let named = limit(&request.model).min(limit(request.asked_model()));
        let cancel = cancel.clone();
        let most = move || {
            cancel
                .model_asked()
                .map_or(named, |model| named.min(limit(&model)))
        };
        let estimate = fixed + estimate_sent_tokens(&request.messages);
        let size = Arc::clone(&self.size);
        *size.lock().unwrap_or_else(PoisonError::into_inner) = Some((most(), estimate));
        let mut counted = 0;
        Box::new(stream.inspect(move |event| {
            if let Ok(ModelEvent::Usage(u)) = event {
                let prompt = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
                if prompt > counted {
                    counted = prompt;
                    *size.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some((most(), usize::try_from(prompt).unwrap_or(usize::MAX)));
                }
            }
        }))
    }

    fn load(&self, handle: &str, mime_type: &str) -> std::result::Result<String, &'static str> {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = loaded.get(handle) {
            return hit.clone();
        }
        let result = load_session_media(self.bundle_root, handle, mime_type);
        if let Err(reason) = result {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "session_media_unavailable",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("handle", handle)
                .attr("reason", reason),
            );
        }
        loaded.insert(handle.to_string(), result.clone());
        result
    }

    /// Puts a saved image's bytes back in `block`.
    fn materialize(&self, block: &mut ContentBlock) {
        if let ContentBlock::Media {
            handle, mime_type, ..
        } = block
            && handle.starts_with(SESSION_MEDIA_SCHEME)
        {
            match self.load(handle, mime_type) {
                Ok(data) => *handle = format!("data:{mime_type};base64,{data}"),
                Err(reason) => {
                    *block = ContentBlock::text(format!("[image unavailable: {reason}]"));
                }
            }
        }
    }

    fn materialized_request<'r>(&self, request: &'r ModelRequest) -> (Cow<'r, ModelRequest>, bool) {
        let mut request = Cow::Borrowed(request);
        // Completed effects remain in the audit history, not in the provider's refused span.
        if request.messages.iter().any(resume::left_out) {
            let sent = request.to_mut();
            resume::note_refused(&mut sent.messages);
            sent.messages.retain(|m| !resume::left_out(m));
        }
        let has_pictures = request
            .messages
            .iter()
            .flat_map(Message::media_handles)
            .next()
            .is_some();
        if has_pictures {
            request
                .to_mut()
                .messages
                .iter_mut()
                .flat_map(Message::media_blocks_mut)
                .for_each(|block| self.materialize(block));
        }
        (request, has_pictures)
    }

    /// Leaves the oldest inline images out of `messages` once they add up to more than `limit`
    /// bytes, and returns what the rest add up to. Half of `limit` goes at a time, so a new image
    /// seldom changes the cached prompt before it. The newest stays, whatever its size, unless
    /// `limit` is 0: the agent has yet to see it.
    fn fit(&self, messages: &mut [Message], limit: usize) -> usize {
        let handles = messages.iter().flat_map(Message::media_handles);
        let inline = handles.filter(|handle| handle.starts_with("data:"));
        let total: usize = inline.map(str::len).sum();
        let part = (limit / 2).max(1);
        let excess = total.saturating_sub(limit).div_ceil(part) * part;
        let mut left_out = 0;
        for block in messages.iter_mut().flat_map(Message::media_blocks_mut) {
            if left_out >= excess {
                break;
            }
            if let ContentBlock::Media {
                handle,
                mime_type,
                alt_text,
            } = block
                && handle.starts_with("data:")
            {
                if limit > 0 && left_out + handle.len() == total {
                    break;
                }
                left_out += handle.len();
                let mut why = "older images make room for newer ones".to_string();
                if let Ok((stored, _)) = store_session_media(self.bundle_root, handle, mime_type) {
                    let digest = stored.trim_start_matches(SESSION_MEDIA_SCHEME);
                    let path = session_media_path(self.bundle_root, digest);
                    why += &format!("; see it again with view_image `{}`", path.display());
                }
                *block = media_note(mime_type, alt_text.as_deref(), &why);
            }
        }
        total - left_out
    }
}

impl ModelExecutor for SessionMediaExecutor<'_> {
    fn picture_handles(&self, request: &ModelRequest) -> Vec<String> {
        // A size-limited picture can fit again after another is omitted.
        let (request, _) = self.materialized_request(request);
        self.inner.picture_handles(&request)
    }

    fn held_back_pictures(&self, request: &ModelRequest) -> Vec<String> {
        let (request, _) = self.materialized_request(request);
        let mut pictures = self.inner.picture_handles(&request);
        let refused = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        // A picture that is in the history twice still goes out while its newer copy does.
        let sent: HashSet<_> = refused.iter().flat_map(Message::media_handles).collect();
        pictures.retain(|handle| !sent.contains(handle.as_str()));
        pictures
    }

    fn room_tokens(&self) -> Option<usize> {
        let size = self.size.lock().unwrap_or_else(PoisonError::into_inner);
        size.map(|(most, measured)| most.saturating_sub(measured))
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        let asked = request;
        let (request, has_pictures) = self.materialized_request(request);
        if !has_pictures {
            return self
                .inner
                .complete(&request, cancel)
                .map(|stream| request.explain_stream_overflow(&request.messages, stream))
                .map(|stream| self.measured(asked, cancel, stream))
                .map_err(|e| request.explain_overflow(&request.messages, e));
        }
        let mut request = request.into_owned();
        let mut limit = self.image_bytes.load(Ordering::SeqCst);
        let mut sent = self.fit(&mut request.messages, limit);
        loop {
            let answer = self.inner.complete(&request, cancel);
            match answer.and_then(until_first_output) {
                Err(error)
                    if sent > 0 && !request.is_handed_over() && is_context_overflow(&error) =>
                {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "request_images_refused",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("image_bytes", sent)
                        .attr("error", error.to_string()),
                    );
                    limit = sent / 2;
                    let fewer = self.fit(&mut request.messages, limit);
                    sent = if fewer < sent {
                        fewer
                    } else {
                        self.fit(&mut request.messages, 0)
                    };
                }
                answer => {
                    // A request refused for what it holds wasn't too big, and a blocked one goes to
                    // the older model with no more images than it had.
                    let fits = matches!(
                        answer,
                        Ok(_)
                            | Err(ModelError::InvalidRequest(_)
                                | ModelError::Refused(_)
                                | ModelError::RefusedForNow { .. })
                    );
                    if fits && sent > 0 {
                        self.image_bytes.store(limit, Ordering::SeqCst);
                    }
                    if matches!(answer, Err(ModelError::InvalidRequest(_))) {
                        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) =
                            request.messages.clone();
                    }
                    // Only here is it known which images the refused request still had.
                    return answer
                        .map(|stream| request.explain_stream_overflow(&request.messages, stream))
                        .map(|stream| self.measured(asked, cancel, stream))
                        .map_err(|e| request.explain_overflow(&request.messages, e));
                }
            }
        }
    }
}

/// The budget of a turn on `model`, reserving its output limit or the lane's `reply_tokens`.
pub fn context_budget(
    model: &str,
    reply_tokens: Option<u32>,
    settings: &ouro_mind::bundle::ContextSettings,
) -> ContextBudget {
    let mut request = ModelRequest::new("", model, Vec::new());
    request.max_tokens = reply_tokens;
    let reply = output_limit(&request, None);
    ContextBudget::for_model(model_context_window(model), reply as usize, settings)
}

/// Tokens a request spends next to its messages: its system blocks and its tool catalog.
fn request_overhead_tokens(system: &[SystemBlock], tools: &[ouro_core::ToolDescriptor]) -> usize {
    let system_text = system
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let visible: Vec<_> = tools.iter().filter(|t| !t.defer_loading).collect();
    estimate_tokens(&[Message::user_text(system_text)])
        + serde_json::to_string(&visible).map_or(0, |s| s.len().div_ceil(4))
}

/// What a provider counted a request as, and what it was estimated at. The two say how many of
/// the provider's tokens an estimated one is, so a chat that has grown or been cut since is
/// sized as it is now.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Measure {
    prompt_tokens: u64,
    estimated_tokens: usize,
}

impl Measure {
    /// How many of the provider's tokens an estimated one is.
    fn scale(&self) -> f64 {
        self.prompt_tokens as f64 / self.estimated_tokens as f64
    }
}

/// `history` as a new turn's requests carry it, each message in its place: without the thinking,
/// which only the turn it belongs to sends.
fn without_thinking(history: &[Message]) -> Vec<Message> {
    let mut sent = history.to_vec();
    for message in &mut sent {
        message.content.retain(|b| !b.is_thinking());
    }
    sent
}

/// `messages` without provider prompt-cache marks. Saved history carries none: each request
/// marks its own copy.
fn without_cache_marks(mut messages: Vec<Message>) -> Vec<Message> {
    for block in messages.iter_mut().flat_map(|m| m.content.iter_mut()) {
        if let ContentBlock::Text { cache_control, .. }
        | ContentBlock::ToolResult { cache_control, .. } = block
        {
            *cache_control = None;
        }
    }
    messages
}

/// Reads `stream` up to its first output event, so an error the provider sends before any
/// output (a context overflow reported inside the stream, say) comes back as the call's own
/// error and the step can be sent again. The events read so far lead the returned stream.
fn until_first_output(mut stream: ModelStream) -> std::result::Result<ModelStream, ModelError> {
    let mut read = Vec::new();
    for event in stream.by_ref() {
        let event = event?;
        let output = !matches!(event, ModelEvent::Usage(_));
        read.push(Ok(event));
        if output {
            break;
        }
    }
    Ok(Box::new(read.into_iter().chain(stream)))
}

/// Where a running turn's own messages start in its loop's history. Guidance that steers the turn
/// (`CancelToken::steer`) joins the history as the sender wrote it, and the conversation layout
/// tells the model only the harness writes `<turn_context>` blocks, so every look-alike tag the
/// sender adds is made inert ([`neutralize_turn_context_tags`]) before the model sees it or the
/// session is saved.
struct TurnGuard {
    /// Where new messages start in the loop's history.
    start: usize,
    /// Openings of this turn's earlier attempts, identified before the request drops their ids.
    attempts: Vec<usize>,
    /// Whether that message opens with the turn's own evidence, the one block left as it is.
    evidence_first: bool,
}

impl TurnGuard {
    fn attempts(history: &[Message], key: &str) -> Vec<usize> {
        history
            .iter()
            .enumerate()
            .filter_map(|(i, m)| (resume::turn_key(m) == Some(key)).then_some(i))
            .collect()
    }

    /// `history` with look-alike tags defused in the text the user side added from `start` on,
    /// except the turn's evidence. Borrowed when there was nothing to defuse.
    fn apply<'h>(&self, history: &'h [Message]) -> Cow<'h, [Message]> {
        let mut defused: Option<Vec<Message>> = None;
        for (i, message) in history.iter().enumerate().skip(self.start) {
            if message.role != Role::User {
                continue;
            }
            let evidence = usize::from(i == self.start && self.evidence_first);
            for (j, block) in message.content.iter().enumerate().skip(evidence) {
                let ContentBlock::Text { text, .. } = block else {
                    continue;
                };
                let Cow::Owned(clean) = neutralize_turn_context_tags(text) else {
                    continue;
                };
                let copy = defused.get_or_insert_with(|| history.to_vec());
                if let ContentBlock::Text { text, .. } = &mut copy[i].content[j] {
                    *text = clean;
                }
            }
        }
        defused.map_or(Cow::Borrowed(history), Cow::Owned)
    }
}

/// The model a conversation turn's loop calls. When the provider rejects a step as too long for
/// its window (`ModelError::ContextOverflow`, from the call or from the stream before any
/// output), it trims what came before the turn ([`ContextBudget::refused_tokens`]), old tool output
/// first and then the oldest messages, and then the turn's own older output if that isn't enough.
/// It sends the step again, twice at most (docs/design/context.md). The loop's own history keeps
/// every message whole; the trimmed session, with the sender's look-alike tags defused
/// ([`TurnGuard`]), is what the provider gets and what the daemon checkpoints and saves
/// ([`TrimmingExecutor::saved`]).
struct TrimmingExecutor<'a> {
    inner: &'a SessionMediaExecutor<'a>,
    budget: ContextBudget,
    session_id: &'a str,
    sink: &'a dyn TelemetrySink,
    clock: &'a dyn Clock,
    guard: TurnGuard,
    /// Where the turn's own steps start, before `guard.start` in a turn that goes on after a
    /// restart or an approval, which a later refusal must hide too. Their output goes only when
    /// taking all that is older isn't enough ([`Self::own_before`]), and their messages never do.
    keep_from: usize,
    /// The session's measure from before the turn.
    earlier_measure: Option<Measure>,
    /// Whose turn it is and the chat it answers: what of the chat's other turns it may be sent
    /// ([`recent_exchange::heard_by`]). Only requests leave the rest out, never what is saved.
    /// The sends come from the stored history: a request's messages don't hold their ids.
    viewer: (Trust, Option<&'a ReplyTo>, outbound_record::TakenSends),
    imessage: Option<ImessageEvidence<'a>>,
    /// Where the turn opens, and the lines only its requests add to its evidence.
    request_lines: Option<(usize, String)>,
    /// Saves what its model calls cost.
    ledger: Option<Arc<dyn ModelCallLog>>,
    state: Mutex<TrimState>,
}

struct ImessageEvidence<'a> {
    daemon: &'a Daemon,
    req: &'a TurnRequest,
    shared: &'a SharedState,
    sends: &'a [(ouro_arc::Moment, bool)],
    base: &'a str,
    history_trust: Trust,
}

impl ImessageEvidence<'_> {
    fn refresh(
        &self,
        messages: &mut [Message],
        opening: usize,
        request_lines: &str,
    ) -> std::result::Result<(), ModelError> {
        let invalid = || {
            ModelError::Invalid(
                "the iMessage turn lost its opening evidence during trimming".into(),
            )
        };
        let past = messages.get(..opening).ok_or_else(invalid)?;
        let news = self
            .daemon
            .imessage_news(self.req, self.shared, self.sends, past, self.history_trust)
            .map_err(|error| ModelError::Invalid(error.to_string()))?;
        let mut evidence = self.base.to_owned();
        push_line(&mut evidence, &news);
        push_line(&mut evidence, request_lines);
        let context = render_turn_context(&evidence).ok_or_else(invalid)?;
        let message = messages.get_mut(opening).ok_or_else(invalid)?;
        if turn_context_of(message).is_none() {
            return Err(invalid());
        }
        message.content[0] = ContentBlock::text(context);
        Ok(())
    }
}

#[derive(Clone, Default)]
struct TrimState {
    /// Messages dropped from the front of the loop's history.
    dropped: usize,
    /// Where in the loop's history the tool results that still have their output start.
    outputs_before: usize,
    outputs: OutputCuts,
    overflow_retries: u32,
    /// What this turn tells of cuts, including any made before the loop started.
    notice: Option<TrimNotice>,
    /// The turn's latest measure: of a request without thinking that held the whole history, as
    /// the lane's own model counted it, never a backup. It stays until that one counts another, so
    /// a refusal inside a stream, which counts nothing, doesn't lose it.
    measured: Arc<Mutex<Option<Measure>>>,
    /// Whether the latest request left out some of the history.
    partial: bool,
    /// The message the latest request's refusal pointed at, and where it is in the loop's
    /// history.
    refused: Option<(Message, usize)>,
}

#[derive(Clone, Default)]
struct TrimNotice {
    times: Option<(u64, u64)>,
    /// The last message of the first request that told it, in the loop's history.
    told_at: Option<usize>,
}

impl TrimState {
    /// Goes on from where a request left it, unless another beside it has cut further since.
    fn follow(&mut self, request: Self) {
        if (request.dropped, request.outputs_before) < (self.dropped, self.outputs_before) {
            self.refused = request.refused;
        } else {
            *self = request;
        }
    }

    /// Notes the messages a trim dropped, if any: an output that left has a line of its own.
    fn note_cut(&mut self, dropped: &[Message]) {
        if dropped.is_empty() {
            return;
        }
        let notice = self.notice.get_or_insert_default();
        notice.told_at = None;
        // Only the harness's opening clock dates a turn, never a timestamp in someone's words.
        for at in dropped
            .iter()
            .filter(|m| m.removed.is_none())
            .filter_map(turn_context_of)
            .filter_map(|block| block.lines().nth(1)?.strip_prefix("time_utc:"))
            .filter(|time| time.is_ascii())
            .filter_map(|time| ouro_arc::parse_iso8601_utc_ms(time).ok())
        {
            notice.widen((at, at));
        }
    }
}

impl TrimNotice {
    /// Takes the cuts `history` holds that no model has seen, whichever turn they were saved
    /// with: its sender may write again instead of retrying it. A guest gets no dates from a
    /// turn with more trust.
    fn unseen(history: &mut [Message], viewer: Trust) -> Option<Self> {
        let mut unseen: Option<Self> = None;
        for pending in history.iter_mut().filter_map(|m| m.pending_trim.take()) {
            let notice = unseen.get_or_insert_default();
            let may_know = !viewer.is_guest() || viewer >= pending.trust;
            if let Some(times) = pending.times.filter(|_| may_know) {
                notice.widen(times);
            }
        }
        unseen
    }

    fn widen(&mut self, (from, to): (u64, u64)) {
        let (first, last) = self.times.get_or_insert((from, to));
        *first = (*first).min(from);
        *last = (*last).max(to);
    }

    fn attach(&self, messages: &mut Vec<Message>, can_peek: bool) {
        let times = match self.times {
            Some((first, last)) if first != last => format!(
                "Known turn times: {} to {}.",
                format_utc_iso8601(first),
                format_utc_iso8601(last)
            ),
            Some((at, _)) => format!("Known turn time: {}.", format_utc_iso8601(at)),
            None => "Turn times unknown.".into(),
        };
        let mut line = format!("Older messages left this chat's context. {times}");
        if can_peek {
            line.push_str(" Check this chat's timeline with peek_session if needed.");
        }
        // Only the request's volatile tail changes, never a cached opening or saved history.
        if let Some(tail) = messages.last_mut()
            && turn_context_of(tail).is_some()
            && let ContentBlock::Text { text, .. } = &mut tail.content[0]
        {
            text.insert_str(text.len() - TURN_CONTEXT_CLOSE.len(), &format!("{line}\n"));
        } else if let Some(block) = render_turn_context(&line) {
            // A later step (including approval resume) can start with tool results or guidance.
            match messages.last_mut() {
                Some(tail) if tail.role == Role::User => {
                    tail.content.push(ContentBlock::text(block))
                }
                _ => messages.push(Message::user_text(block)),
            }
        }
    }
}

/// The message that opened turn `key` in the `saved` history.
fn turn_opening<'h>(saved: &'h mut [Message], key: &str) -> Option<&'h mut Message> {
    (saved.iter_mut()).rfind(|m| resume::turn_key(m) == Some(key))
}

impl<'a> TrimmingExecutor<'a> {
    fn new(
        inner: &'a SessionMediaExecutor<'a>,
        budget: ContextBudget,
        session_id: &'a str,
        sink: &'a dyn TelemetrySink,
        clock: &'a dyn Clock,
        guard: TurnGuard,
        viewer: (Trust, Option<&'a ReplyTo>, outbound_record::TakenSends),
    ) -> Self {
        Self {
            inner,
            budget,
            session_id,
            sink,
            clock,
            keep_from: guard.start,
            guard,
            earlier_measure: None,
            viewer,
            imessage: None,
            request_lines: None,
            ledger: None,
            state: Mutex::new(TrimState::default()),
        }
    }

    /// Adds `lines` to the evidence of the message at `at` in the loop's history, in what this
    /// turn sends and never in what is saved: they may not be for the chat's next turn. Everyone
    /// who reads the chat may see them, so they stay when the rest is cut for its viewer.
    fn only_in_requests(&mut self, at: usize, lines: String) {
        self.request_lines = Some((at, lines));
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TrimState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn heard<'h>(&self, guarded: &'h [Message]) -> Cow<'h, [Message]> {
        let (trust, room, sends) = &self.viewer;
        recent_exchange::left_in(
            *trust,
            *room,
            guarded,
            self.guard.start,
            sends,
            &self.guard.attempts,
        )
    }

    /// `history` as it should be checkpointed and saved: defused, without what a step trimmed.
    fn saved<'h>(&self, history: &'h [Message]) -> Cow<'h, [Message]> {
        let state = self.state();
        let dropped = state.dropped.min(history.len());
        let mut saved = match self.guard.apply(history) {
            Cow::Borrowed(h) if state.outputs_before <= state.dropped => {
                Cow::Borrowed(&h[dropped..])
            }
            h => Cow::Owned(self.trimmed(&state, &h)),
        };
        if history[..dropped].iter().any(|m| !m.read_notes.is_empty()) {
            outbound_record::keep_send_ids(&history[..dropped], saved.to_mut());
        }
        saved
    }

    /// Marks the turn's saved `opening` with a cut that no model has answered since, for the next
    /// turn to tell. `history` is the loop's own.
    fn keep_untold(&self, history: &[Message], opening: Option<&mut Message>) {
        let state = self.state();
        let Some(notice) = &state.notice else { return };
        let since = notice.told_at.and_then(|at| history.get(at..));
        if since.is_some_and(|since| since.iter().any(|m| m.role == Role::Assistant)) {
            return;
        }
        if let Some(opening) = opening {
            opening.pending_trim = Some(PendingTrim {
                times: notice.times,
                trust: self.viewer.0,
            });
        }
    }

    /// The loop's `history` without what its steps trimmed.
    fn trimmed(&self, state: &TrimState, history: &[Message]) -> Vec<Message> {
        let mut kept = history.get(state.dropped..).unwrap_or_default().to_vec();
        state
            .outputs
            .apply(&mut kept, state.dropped, self.inner.bundle_root);
        kept
    }

    /// Where in the loop's `history` the turn's own output that may leave ends: its newest step,
    /// whose output the model hasn't answered yet, keeps all of it.
    fn own_before(&self, history: &[Message]) -> usize {
        let newest = history.iter().rposition(|m| m.role == Role::Assistant);
        self.guard.start.max(newest.unwrap_or_default())
    }

    /// `request` with only the messages and outputs its turn still sends.
    fn visible(&self, request: &ModelRequest) -> ModelRequest {
        let guarded = self.guard.apply(&request.messages);
        let heard = self.heard(&guarded);
        ModelRequest {
            messages: self.trimmed(&self.state(), &heard),
            ..request.clone()
        }
    }

    /// How many of the loop's messages its steps have dropped.
    fn dropped(&self) -> usize {
        self.state().dropped
    }

    /// The turn's latest [`Measure`], if the provider has reported one.
    fn measure(&self) -> Option<Measure> {
        Self::latest_measure(&self.state())
    }

    fn latest_measure(state: &TrimState) -> Option<Measure> {
        *(state.measured.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    /// The message the turn's last request was refused for, if the provider pointed at one,
    /// and where it is in the loop's history.
    fn refused(&self) -> Option<(Message, usize)> {
        self.state().refused.clone()
    }

    /// Notes which of `sent` (the loop's history from `first` on) a refusal points at, as `stored`,
    /// the whole history, holds it when what was sent leaves some of it out.
    fn note_refusal(
        state: &mut TrimState,
        sent: &[Message],
        stored: Option<&[Message]>,
        first: usize,
        result: std::result::Result<ModelStream, ModelError>,
    ) -> std::result::Result<ModelStream, ModelError> {
        state.refused = match &result {
            Err(ModelError::InvalidRequest(detail)) => ouro_core::message::pointed_message(detail)
                .and_then(|n| {
                    // The provider counted the notes too.
                    let mut counted = sent.to_vec();
                    resume::note_refused(&mut counted);
                    ouro_core::message::sendable_with_sources(&counted)
                        .get(n)?
                        .0
                })
                .and_then(|i| {
                    let whole = stored.and_then(|h| h.get(first + i));
                    let message = whole.unwrap_or(&sent[i]).clone();
                    // Looked up in saved history, which carries no cache marks.
                    let message = without_cache_marks(vec![message]).pop()?;
                    Some((message, first + i))
                }),
            _ => None,
        };
        result
    }

    /// Adds what happened between the turn's steps to its report.
    fn annotate(&self, report: &mut TurnReport) {
        let state = self.state();
        report.trimmed_messages += state.dropped;
        report.overflow_retries = state.overflow_retries;
    }

    /// Sends `request`, with `messages` in place of its own when they differ.
    fn send(
        &self,
        request: &ModelRequest,
        messages: Option<&[Message]>,
        cancel: &CancelToken,
        state: &mut TrimState,
    ) -> std::result::Result<ModelStream, ModelError> {
        let cancel = &costs::counted(cancel, self.ledger.as_ref());
        // An overflow retry can cut the opening whose record made a verdict alone enough, so this
        // turn's notice is made again from what this request keeps.
        let refreshed = match &self.imessage {
            Some(imessage) => {
                let mut messages = messages.unwrap_or(&request.messages).to_vec();
                let start = self.guard.start;
                let lines = self.request_lines.as_ref().filter(|(at, _)| *at == start);
                let lines = lines.map_or("", |(_, lines)| lines.as_str());
                imessage.refresh(&mut messages, start - state.dropped, lines)?;
                Some(messages)
            }
            None => None,
        };
        let messages = refreshed.as_deref().or(messages);
        let carried = messages.unwrap_or(&request.messages);
        // A provider can count more thinking than it shows, and the next turn sends none of it.
        let thinks = |m: &Message| m.content.iter().any(ContentBlock::is_thinking);
        // An older model that takes over a blocked turn counts for itself, not for the session.
        let own = request.fallback.is_none();
        let estimate = (own && !state.partial && !carried.iter().any(thinks)).then(|| {
            request_overhead_tokens(&request.system, &request.tools)
                + estimate_sent_tokens(carried)
                + replayed_schema_tokens(carried, &request.tools)
        });
        let stream = match (messages, &mut state.notice) {
            (None, None) => self.inner.complete(request, cancel)?,
            (messages, notice) => {
                let mut messages = messages.unwrap_or(&request.messages).to_vec();
                if let Some(notice) = notice {
                    let last = state.dropped + messages.len().saturating_sub(1);
                    notice.told_at.get_or_insert(last);
                    let can_peek = self.viewer.0 == Trust::Family
                        && request.tools.iter().any(|tool| tool.name == "peek_session");
                    notice.attach(&mut messages, can_peek);
                }
                apply_conversation_cache_checkpoint(&mut messages, 1);
                // Every field is named, so a new one can't be left behind here.
                let sent = ModelRequest {
                    messages,
                    lane: request.lane.clone(),
                    model: request.model.clone(),
                    system: request.system.clone(),
                    tools: request.tools.clone(),
                    max_tokens: request.max_tokens,
                    thinking: request.thinking.clone(),
                    effort: request.effort,
                    never_stand_in: request.never_stand_in.clone(),
                    fallback: request.fallback.clone(),
                    on_backup: request.on_backup.clone(),
                    partway: request.partway,
                    silent_chat: request.silent_chat.clone(),
                    ends_turn: request.ends_turn,
                    beside_another: request.beside_another,
                };
                self.inner.complete(&sent, cancel)?
            }
        };
        let Some(estimate) = estimate else {
            return until_first_output(stream);
        };
        // A request's whole prompt is its uncached input plus what it read from and wrote to
        // the cache: every provider wire reports it that way.
        let measured = Arc::clone(&state.measured);
        let mut most = 0;
        let stream: ModelStream = Box::new(stream.inspect(move |event| {
            if let Ok(ModelEvent::Usage(u)) = event
                && !u.by_another
            {
                let prompt = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
                if prompt > most {
                    most = prompt;
                    *measured.lock().unwrap_or_else(PoisonError::into_inner) = Some(Measure {
                        prompt_tokens: prompt,
                        estimated_tokens: estimate,
                    });
                }
            }
        }));
        until_first_output(stream)
    }
}

impl ModelExecutor for TrimmingExecutor<'_> {
    fn picture_handles(&self, request: &ModelRequest) -> Vec<String> {
        self.inner.picture_handles(&self.visible(request))
    }

    fn held_back_pictures(&self, request: &ModelRequest) -> Vec<String> {
        self.inner.held_back_pictures(&self.visible(request))
    }

    fn room_tokens(&self) -> Option<usize> {
        self.inner.room_tokens()
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        // Not under the lock: a first word is asked for while this request still says nothing.
        let mut state = self.state().clone();
        let answer = self.complete_from(&mut state, request, cancel);
        if !cancel.is_dropped() {
            self.state().follow(state);
        }
        answer
    }
}

impl TrimmingExecutor<'_> {
    /// Sends `request` with what `state` says was cut, and cuts more if the provider finds it too
    /// long.
    fn complete_from(
        &self,
        state: &mut TrimState,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        // The loop's history with the sender's look-alike tags defused and what an earlier step
        // trimmed left out; sent in place of the request's own messages when that changed them.
        let guarded = self.guard.apply(&request.messages);
        let (trust, room, _) = &self.viewer;
        let mut history = self.heard(&guarded);
        // Added evidence and a hidden name leave nothing out, so such a request still measures the
        // history.
        state.partial = matches!(history, Cow::Owned(_));
        if let Some((at, lines)) = &self.request_lines
            && let Some(block) = (history.get(*at).and_then(turn_context_of))
                .and_then(|block| ouro_mind::prompt::extend_turn_context(block, lines))
        {
            history.to_mut()[*at].content[0] = ContentBlock::text(block);
        }
        if trust.is_guest() {
            outbound_record::hide_sessions(&mut history, *room);
        }
        let rewritten = matches!(history, Cow::Owned(_));
        let differs = rewritten || matches!(guarded, Cow::Owned(_));
        // A refused item is looked up in the stored history, which holds it whole.
        let stored = rewritten.then_some(&*guarded);
        let session = (state.dropped > 0 || state.outputs_before > 0 || differs)
            .then(|| without_cache_marks(self.trimmed(state, &history)));
        let may_trim = !request.is_handed_over();
        let mut overflow = match self.send(request, session.as_deref(), cancel, state) {
            Err(error) if may_trim && is_context_overflow(&error) => {
                let sent = session.as_deref().unwrap_or(&request.messages);
                request.explain_overflow(sent, error)
            }
            other => {
                let sent = session.as_deref().unwrap_or(&request.messages);
                let first = state.dropped;
                return Self::note_refusal(state, sent, stored, first, other);
            }
        };
        let mut working = session.unwrap_or_else(|| without_cache_marks(history.to_vec()));
        // Sized from the request itself, so every caller's instructions and tools count.
        let overhead = request_overhead_tokens(&request.system, &request.tools);
        let mut budget = self.budget.after_refusal().with_fixed(overhead);
        let measure = Self::latest_measure(state).or(self.earlier_measure);
        let known = measure
            .map(|m| {
                let scaled = |estimate: usize| (estimate as f64 * m.scale()) as usize;
                let fixed = scaled(overhead);
                (
                    fixed,
                    fixed
                        + scaled(
                            estimate_sent_tokens(&working)
                                + replayed_schema_tokens(&working, &request.tools),
                        ),
                )
            })
            .filter(|(_, size)| budget.explains_refusal(*size))
            .map(|(fixed, size)| {
                budget.fixed_tokens = fixed;
                size
            });
        // First by the size the provider's counts give, which can be too low: it may count thinking
        // it doesn't show. Refused again, or without such a size, as if the chat were far too long.
        for size in known.map(Some).into_iter().chain([None]) {
            // The cut is made in the saved history too, so it is chosen where every call is in
            // sight.
            let whole = self.trimmed(state, &guarded);
            let trim = trim_report_with_tools(
                &whole,
                &working,
                &budget,
                budget.refused_tokens(size),
                self.keep_from.saturating_sub(state.dropped),
                self.own_before(&guarded).saturating_sub(state.dropped),
                &request.tools,
            );
            if !trim.trimmed() {
                continue;
            }
            state.note_cut(&working[..trim.messages_dropped]);
            trim.outputs.apply(&mut working, 0, self.inner.bundle_root);
            working.drain(..trim.messages_dropped);
            let offset = state.dropped;
            state.outputs.extend(trim.outputs, offset);
            state.outputs_before = (state.outputs_before).max(state.dropped + trim.outputs_before);
            state.dropped += trim.messages_dropped;
            state.overflow_retries += 1;
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "context_overflow_retry",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", self.session_id)
                .attr("error", overflow.to_string())
                .attr("messages_before", trim.messages_before)
                .attr("messages_dropped", trim.messages_dropped)
                .attr("outputs_dropped", trim.outputs_dropped),
            );
            match self.send(request, Some(&working), cancel, state) {
                Err(error) if is_context_overflow(&error) => {
                    overflow = request.explain_overflow(&working, error);
                }
                other => {
                    let first = state.dropped;
                    return Self::note_refusal(state, &working, stored, first, other);
                }
            }
        }
        state.refused = None;
        Err(overflow)
    }
}

/// Every model a refused turn asked, or its own alone when nobody kept a list.
fn models_tried(
    cancel: &ouro_core::CancelToken,
    model: &str,
    why: &ouro_core::Refusal,
) -> Vec<ouro_core::TriedModel> {
    let mut tried = cancel.models_tried();
    if tried.is_empty() {
        tried.push(ouro_core::TriedModel {
            model: model.to_string(),
            outcome: why.to_string(),
            said: why.said().cloned(),
        });
    }
    tried
}

/// Whether `boot_id` names an earlier start of this machine. On Windows, which names none, never.
fn earlier_boot(boot_id: Option<&str>) -> bool {
    boot_id.is_some_and(|id| {
        ouro_sandbox::boot_session_id().is_some_and(|now| !now.eq_ignore_ascii_case(id))
    })
}

/// How a turn for an earlier start of this machine ended ([`TurnRequest::boot_id`]).
fn ended_with_boot() -> Value {
    json!({"status": "cancelled", "text": ""})
}

/// Withdraws the question `cp` asks. Whether it did: one that somebody just answered stays.
fn drop_approval(arc: &ArcStore, cp: &ouro_core::policy::ApprovalCheckpoint) -> Result<bool> {
    let Some(now) = arc.get_approval_with_generation(&cp.id)? else {
        return Ok(true);
    };
    Ok(now.checkpoint.stage.is_pending()
        && arc.retire_approval_if_generation_with_disposition(
            &cp.id,
            now.generation,
            ApprovalDisposition::Cancelled,
        )?)
}

/// `sink`, whose warnings also go to stderr, scrubbed, when stderr is a log (`logs`).
pub(crate) fn log_sink(
    sink: &Arc<surface_usage::LedgerSink>,
    logs: &AtomicBool,
    redactor: &Arc<SecretRedactor>,
) -> Arc<dyn TelemetrySink> {
    let sink = Arc::clone(sink) as Arc<dyn TelemetrySink>;
    if !logs.load(Ordering::SeqCst) {
        return sink;
    }
    Arc::new(RedactingSink::new(
        EchoSink::stderr(sink, Level::Warn),
        Arc::clone(redactor),
    ))
}

/// What a turn's engine reports to. Of its events only a prompt refused as too long also goes to
/// `log`: others, such as a failed hook's, can quote what the turn was about.
pub(crate) struct TurnSink {
    pub(crate) sink: Arc<surface_usage::LedgerSink>,
    pub(crate) log: Arc<dyn TelemetrySink>,
}

impl TelemetrySink for TurnSink {
    fn emit(&self, event: TelemetryEvent) {
        match event.name.as_str() {
            "context_overflow" => self.log.emit(event),
            _ => self.sink.emit(event),
        }
    }
}

fn report(key: &str, status: &str, text: &str) -> TurnReport {
    TurnReport {
        refusal_code: None,
        models_tried: Vec::new(),
        said: String::new(),
        status: status.into(),
        text: text.into(),
        steps: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        trimmed_messages: 0,
        overflow_retries: 0,
        approval: None,
        inbound_key: key.into(),
        events: Vec::new(),
        delivered: Vec::new(),
        rest: None,
        undelivered_guidance: 0,
        call_ran: None,
    }
}

/// Where the calls of no one session are saved, once the daemon's state is open.
type BackgroundLedger = Arc<OnceLock<Arc<dyn ModelCallLog>>>;

/// Answers sampling for bundle MCP servers configured with `"sampling": true`, and reads memories
/// for a search, on the model the inner lane has now (the outward lane's when it names none).
fn lane_sampler(
    live: &Arc<Mutex<Arc<providers::LiveLanes>>>,
    lanes: &Arc<Mutex<Option<LaneExecutorRegistry>>>,
    background: &BackgroundLedger,
    sink: Arc<dyn TelemetrySink>,
) -> Arc<sampling::LaneSampler> {
    let background = Arc::clone(background);
    let live_for_list = Arc::clone(live);
    let live = Arc::clone(live);
    let model = move || {
        let live = Arc::clone(&live.lock().unwrap_or_else(PoisonError::into_inner));
        [LaneName::Inner, LaneName::Outward]
            .into_iter()
            .find_map(|lane| live.agent.lane(lane).model.clone())
            .unwrap_or_default()
    };
    let now = Arc::clone(&live_for_list);
    let never = move || {
        let live = Arc::clone(&*now.lock().unwrap_or_else(PoisonError::into_inner));
        live.agent.never_stand_in.clone()
    };
    Arc::new(
        sampling::LaneSampler::following(Arc::clone(lanes), model)
            .with_telemetry(sink)
            .counting(move || background.get().cloned())
            .never_asking(never),
    )
}

/// What the status budget left unread: why, and the values, by their names in the status.
#[derive(Default)]
struct Unread {
    why: Option<String>,
    parts: Vec<String>,
}

impl Unread {
    /// What `read` found, or `None` when the budget stopped it. Any other error is the caller's.
    fn note<T>(&mut self, part: &str, read: ouro_arc::Result<T>) -> Result<Option<T>> {
        match read {
            Err(stopped @ ouro_arc::ArcError::ReadStopped { .. }) => {
                self.why.get_or_insert_with(|| stopped.to_string());
                self.leave(part);
                Ok(None)
            }
            read => Ok(Some(read?)),
        }
    }

    /// The same, of an opened `store`: `empty` where the agent has no database yet.
    fn ask<T>(
        &mut self,
        part: &str,
        store: &Option<Option<ArcStore>>,
        empty: T,
        read: impl FnOnce(&ArcStore) -> ouro_arc::Result<T>,
    ) -> Result<Option<T>> {
        match store {
            Some(Some(arc)) => self.note(part, read(arc)),
            Some(None) => Ok(Some(empty)),
            None => {
                self.leave(part);
                Ok(None)
            }
        }
    }

    fn leave(&mut self, part: &str) {
        if !self.parts.iter().any(|p| p == part) {
            self.parts.push(part.to_string());
        }
    }
}

impl Daemon {
    pub fn open(bundle_dir: impl AsRef<Path>) -> Result<Self> {
        let bundle = Bundle::load(bundle_dir)?;
        let workspace_root = bundle.root().to_path_buf();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let redactor = Arc::new(SecretRedactor::new());
        let extensions = Arc::new(BundleExtensions::load(bundle.root(), Vec::new(), None));
        let credentials = CredentialManager::new(bundle.agent.name.clone(), Arc::clone(&redactor));
        let credentials = match ouro_vault::AgentVault::of(bundle.root()) {
            Some(vault) => credentials.with_agent_vault(vault),
            None => credentials,
        };
        let credentials = Arc::new(credentials);
        let lanes = Arc::new(Mutex::new(None));
        let background = BackgroundLedger::default();
        let live_lanes = providers::LiveLanes::new(bundle.agent.clone());
        let live_lanes = Arc::new(Mutex::new(Arc::new(live_lanes)));
        let sink = Arc::new(surface_usage::LedgerSink::new(Arc::clone(&redactor)));
        let mcp_tools = Arc::new(
            McpClientTools::from_bundle(
                bundle.root(),
                Arc::clone(&credentials),
                Arc::clone(&redactor),
            )
            .with_sampler(lane_sampler(&live_lanes, &lanes, &background, sink.clone()))
            .with_startup_log(Arc::new(EchoSink::stderr(sink.clone(), Level::Info))),
        );
        let sense_host = Arc::new(Mutex::new(None));
        let (stopping, leaving) = (CancelToken::new(), CancelToken::new());
        Ok(Self {
            live_lanes,
            watcher: Arc::new(Mutex::new(BundleWatcher::new(bundle.clone()))),
            versions: Arc::new(BundleVersion::new(bundle, extensions)),
            workspace_root,
            desk_home: None,
            work_home: heart::work_home(),
            starters: Mutex::default(),
            on_cards: Mutex::default(),
            plugin_fetcher: Arc::new(hands::desk::fetch_plugins),
            instructions: hands::desk::instructions(&[]),
            clock,
            redactor,
            sink: Arc::clone(&sink),
            sandbox: OnceLock::new(),
            credentials,
            mcp_tools,
            last_words: friends_living::LastWords::default(),
            custom_tools: None,
            extra_tools: Vec::new(),
            looks_soon: heart::looks::SOON,
            looks_quick: heart::looks::QUICK,
            lets_go_after: LETS_GO_AFTER,
            commands_apart: Arc::new(CommandsApart::new(leaving.clone(), stopping.clone())),
            messages_home: ouro_mind::user_home_dir().filter(|_| cfg!(target_os = "macos")),
            wakes: Arc::default(),
            policy: PolicyEngine::default(),
            state: OnceLock::new(),
            background,
            machine: None,
            on_trial: None,
            copies: Arc::default(),
            state_init: Mutex::new(()),
            old_asks_going: Arc::default(),
            sense_host: Arc::clone(&sense_host),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            habit_runs: Mutex::default(),
            habits_after_person: Mutex::default(),
            scheduler_tick_ms: AtomicU64::new(DEFAULT_SCHEDULER_TICK.as_millis() as u64),
            version_holder: version_notice::Holder::default(),
            first_scan_ms: OnceLock::new(),
            steering: Arc::new(Steering::new(sense_host, sink)),
            lanes,
            lane_lookup: Mutex::new(None),
            handed_lanes: std::sync::OnceLock::new(),
            habit_runner_slot: HabitRunnerSlot::new(),
            progress: heart::progress::Progress::default(),
            serves: AtomicBool::new(false),
            foreground: None,
            stopping,
            leaving,
            unsettled: AtomicUsize::new(0),
            silent_restarts: Mutex::default(),
            logs_providers: Arc::default(),
            in_doubt: Mutex::default(),
            unanswered_wake: Mutex::default(),
            #[cfg(windows)]
            foreground_exits: ouro_sandbox::ForegroundExits::default(),
            #[cfg(windows)]
            observe_commands: AtomicBool::new(false),
            newer_models: Mutex::default(),
            shelf: Shelf::default(),
        })
    }

    /// Attaches `model` as the outward lane's executor; the inner lane gets its own, as
    /// [`Self::lane_executors_for`] describes.
    pub fn set_model(&self, model: Arc<dyn ModelExecutor>) {
        self.set_lane_executors(self.lane_executors_for(LaneName::Outward, model));
    }

    /// Installs the per-lane executors the daemon uses for work it starts on its own.
    pub fn set_lane_executors(&self, lanes: LaneExecutorRegistry) {
        *self.lanes.lock().unwrap_or_else(PoisonError::into_inner) = Some(lanes);
    }

    /// The per-lane executors for a daemon handed `executor` for `lane`. The other lane:
    /// - is left out when `agent.json` doesn't configure it, so it falls back to the outward
    ///   executor;
    /// - shares `executor` when both lanes name the same provider and neither has a
    ///   `providerFallback` chain;
    /// - otherwise gets its own executor, built from `agent.json` and the stored credentials on
    ///   its first request, so a lane never runs on the other lane's provider.
    pub fn lane_executors_for(
        &self,
        lane: LaneName,
        executor: Arc<dyn ModelExecutor>,
    ) -> LaneExecutorRegistry {
        let other = match lane {
            LaneName::Outward => LaneName::Inner,
            LaneName::Inner => LaneName::Outward,
        };
        let live = self.live_lanes();
        let agent = &live.agent;
        let other_executor: Option<Arc<dyn ModelExecutor>> = if !agent.lane(other).is_complete() {
            None
        } else if lanes_share_executor(agent) {
            Some(Arc::clone(&executor))
        } else {
            let lookup = self.stored_lookup().unwrap_or_default();
            Some(self.make_deferred_executor(other, &lookup))
        };
        self.handed_lanes.get_or_init(|| {
            if lanes_share_executor(agent) {
                vec![lane, other]
            } else {
                vec![lane]
            }
        });
        match (lane, other_executor) {
            (LaneName::Outward, Some(inner)) => {
                LaneExecutorRegistry::new(executor).with_inner(inner)
            }
            (LaneName::Outward, None) => LaneExecutorRegistry::new(executor),
            (LaneName::Inner, Some(outward)) => {
                LaneExecutorRegistry::new(outward).with_inner(executor)
            }
            (LaneName::Inner, None) => {
                LaneExecutorRegistry::new(Arc::clone(&executor)).with_inner(executor)
            }
        }
    }

    /// Lets work the daemon starts on its own use the first live turn's executor (for that
    /// turn's lane) when no control server installed per-lane executors.
    fn adopt_turn_executor(&self, lane: LaneName, model: &Arc<dyn ModelExecutor>) {
        let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        if lanes.is_none() {
            *lanes = Some(self.lane_executors_for(lane, Arc::clone(model)));
        }
    }

    pub fn attach_sense_host(&self, host: Host) {
        *self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(host);
    }

    /// What a message sent now carries to each Family agent beside its words, under `boards` by
    /// DID, with the agents' `names` and what `senses.a2a.keepOffBoard` keeps off (`kept_off`).
    pub fn peer_board(&self) -> Value {
        let bundle = self.bundle();
        let hours = bundle.agent.context.now_board_hours;
        let arc = self.report_store().ok().flatten();
        let now = self.clock.now_ms();
        peer_board::made(bundle.root(), arc.as_ref(), hours, now, &self.redactor)
    }

    pub fn detach_sense_host(&self) {
        *self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub fn sense_host(&self) -> Option<Host> {
        self.sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace_root = workspace.into();
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Waits this long for a chat's reads before its turn goes on without them, for a caller that
    /// holds one on purpose.
    pub fn with_looks_waited_for(mut self, soon: std::time::Duration) -> Self {
        self.looks_soon = soon;
        self
    }

    /// Waits this long for each read after that, or once they write again.
    pub fn with_quick_looks_waited_for(mut self, quick: std::time::Duration) -> Self {
        self.looks_quick = quick;
        self
    }

    /// Lets a chat's turn go on without what is stuck after this long, once there is something for
    /// it to read, for a caller that holds it up on purpose.
    pub fn with_stuck_steps_waited_for(mut self, after: std::time::Duration) -> Self {
        self.lets_go_after = after;
        self
    }

    /// Reads the Messages of the person whose home folder this is, wherever it runs.
    pub fn with_messages_home(mut self, home: &Path) -> Self {
        self.messages_home = Some(home.into());
        self
    }

    /// Looks for Desk's work starter in `home` rather than where this user's keeps its state.
    pub fn with_work_home(mut self, home: &Path) -> Self {
        self.work_home = Some(home.into());
        self
    }

    /// Runs as machine `id` rather than the one `~/.ouro-cli/machine.json` names.
    pub fn with_machine(mut self, id: &str) -> Self {
        self.machine = Some(id.into());
        self
    }

    /// Doesn't count a turn's start towards [`MAX_TURN_ATTEMPTS`] while `on_trial` says that an
    /// update is still finding out whether this build runs well.
    pub fn with_trial(mut self, on_trial: ouro_arc::OnTrial) -> Self {
        self.on_trial = Some(on_trial);
        self
    }

    pub fn with_sandbox(self, sandbox: Arc<Sandbox>) -> Self {
        let _ = self.sandbox.set(sandbox);
        self
    }

    pub fn with_credentials(mut self, credentials: Arc<CredentialManager>) -> Self {
        self.credentials = credentials;
        self.with_configured_mcp()
    }

    /// Gives the agent the Desk that `home` holds: its skills, and a server for each of its
    /// desks, then the plugins `agent.json` names. An agent that turned Desk off gets only those.
    pub fn with_desk(mut self, home: Option<PathBuf>) -> Self {
        self.desk_home = home;
        let bundle = self.bundle().clone();
        let extensions = self.load_extensions(&bundle);
        self.versions = Arc::new(BundleVersion::new(bundle, extensions));
        self.with_configured_mcp()
    }

    pub fn desk_home(&self) -> Option<PathBuf> {
        self.desk_home.clone()
    }

    /// The agent's Desk, or why this machine has none; `None` when it does without.
    pub fn desk(&self) -> Option<std::result::Result<ouro_hands::plugins::Plugin, String>> {
        let home = self.desk_home.as_deref()?;
        let on = self.versions.latest().bundle.agent.desk;
        on.then(|| hands::desk::load(home))
    }

    /// The skills and plugins of `bundle`, with the agent's Desk and the plugins `agent.json`
    /// names when this machine has them.
    fn load_extensions(&self, bundle: &Bundle) -> Arc<BundleExtensions> {
        let mut plugins: Vec<_> = self
            .desk()
            .filter(|desk| desk.is_ok())
            .into_iter()
            .collect();
        let mut absent = Vec::new();
        let mut broken = Vec::new();
        for (home, name) in self.named_plugins(bundle) {
            if hands::desk::missing(home, name).is_some() {
                absent.push((home.to_path_buf(), name.clone()));
            } else {
                let (home, name) = (home.to_path_buf(), name.clone());
                let load = move || hands::desk::load_named(&home, &name);
                plugins.push(BundleExtensions::load_or_watch(&mut broken, load));
            }
        }
        let latest = self.versions.latest();
        let mut extensions =
            BundleExtensions::load(bundle.root(), plugins, Some(&latest.extensions));
        extensions.absent = absent;
        extensions.broken.append(&mut broken);
        Arc::new(extensions)
    }

    /// The plugins `agent.json` names, each with the home folder it is kept in.
    fn named_plugins<'a>(
        &'a self,
        bundle: &'a Bundle,
    ) -> impl Iterator<Item = (&'a Path, &'a String)> {
        let home = self.desk_home.as_deref();
        home.into_iter()
            .flat_map(|home| bundle.agent.plugins.iter().map(move |name| (home, name)))
    }

    /// Downloads the plugins the agent names that this machine lacks, on a thread of its own, so
    /// no turn waits for it. The turn that starts after one has come loads it.
    fn fetch_missing_plugins(&self, bundle: &Bundle) {
        let due = self
            .named_plugins(bundle)
            .filter(|(home, name)| hands::desk::due(home, name));
        let due: Vec<String> = due.map(|(_, name)| name.clone()).collect();
        let Some(home) = self.desk_home.clone().filter(|_| !due.is_empty()) else {
            return;
        };
        if Arc::strong_count(&self.plugin_fetcher) == 1 {
            let fetch = Arc::clone(&self.plugin_fetcher);
            // Why one didn't come is kept beside it, for the agent and `doctor`.
            std::thread::spawn(move || fetch(&home, &due));
        }
    }

    /// The MCP servers `agent.json` configures, then Desk's, and what is wrong with the former.
    /// A server the agent configured under one of Desk's names is the one it gets.
    pub fn mcp_entries(&self) -> (Vec<McpServerEntry>, Vec<String>) {
        let (mut entries, diagnostics) = load_bundle_mcp_entries(self.bundle().root());
        entries.extend(self.desk_servers(&entries));
        (entries, diagnostics)
    }

    /// A client for `entries` that isn't the running daemon's: it starts servers of its own, asks
    /// the agent's own model when one of them samples, and leaves the daemon's notes about its
    /// servers alone.
    pub fn own_mcp_client(
        &self,
        entries: Vec<McpServerEntry>,
        diagnostics: Vec<String>,
    ) -> McpClientTools {
        let inner = self.make_deferred_executor(LaneName::Inner, &CredentialLookup::default());
        let lanes = Arc::new(Mutex::new(Some(LaneExecutorRegistry::new(inner))));
        McpClientTools::from_entries(
            self.bundle().root(),
            entries,
            diagnostics,
            Arc::clone(&self.credentials),
            Arc::clone(&self.redactor),
        )
        .with_sampler(lane_sampler(
            &self.live_lanes,
            &lanes,
            &self.background,
            self.telemetry_sink(),
        ))
        .with_before_start(self.desk_restorer())
        .without_stderr_files()
    }

    /// Gets Desk again when one of its servers starts and its copy is gone.
    fn desk_restorer(&self) -> hands::mcp_client::BeforeStart {
        let home = self.desk_home.clone();
        Arc::new(move |entry| match (&home, &entry.transport) {
            (Some(home), hands::mcp_client::McpEntryTransport::Stdio { cwd: Some(cwd), .. })
                if *cwd == hands::desk::root(home) =>
            {
                hands::desk::restore(home)
            }
            _ => Ok(()),
        })
    }

    /// Desk's servers, without any whose name one of the `configured` servers has.
    fn desk_servers(&self, configured: &[McpServerEntry]) -> Vec<McpServerEntry> {
        let home = self.desk_home.as_deref();
        let Some(home) = home.filter(|_| self.versions.latest().bundle.agent.desk) else {
            return Vec::new();
        };
        let mut servers = hands::desk::servers(&hands::desk::root(home), self.bundle().root());
        servers.retain(|s| configured.iter().all(|e| e.name != s.name));
        servers
    }

    fn with_configured_mcp(mut self) -> Self {
        let (mut entries, diagnostics) = load_bundle_mcp_entries(self.bundle().root());
        let desk = self.desk_servers(&entries);
        self.instructions = hands::desk::instructions(&desk);
        entries.extend(desk);
        self.mcp_tools = Arc::new(
            McpClientTools::from_entries(
                self.bundle().root(),
                entries,
                diagnostics,
                Arc::clone(&self.credentials),
                Arc::clone(&self.redactor),
            )
            .with_sampler(lane_sampler(
                &self.live_lanes,
                &self.lanes,
                &self.background,
                self.telemetry_sink(),
            ))
            .with_before_start(self.desk_restorer())
            .with_startup_log(Arc::new(EchoSink::stderr(
                self.telemetry_sink(),
                Level::Info,
            ))),
        );
        self
    }

    /// The MCP servers' settings, until something else holds them.
    pub fn mcp_tools_mut(&mut self) -> Option<&mut McpClientTools> {
        Arc::get_mut(&mut self.mcp_tools)
    }

    pub fn mcp_tools(&self) -> &Arc<McpClientTools> {
        &self.mcp_tools
    }

    pub fn with_tools(mut self, tools: Box<dyn ToolExecutor>) -> Self {
        self.custom_tools = Some(Arc::from(tools));
        self
    }

    pub fn with_extra_tools(mut self, tools: Arc<dyn ToolExecutor>) -> Self {
        self.extra_tools.push(tools);
        self
    }

    /// The bundle as of the latest turn or scheduler tick: edits to its files are picked up as
    /// each one starts ([`Daemon::refresh_bundle`]).
    pub fn bundle(&self) -> &Bundle {
        &self.versions.latest().bundle
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    pub fn redactor(&self) -> Arc<SecretRedactor> {
        Arc::clone(&self.redactor)
    }

    pub fn credentials(&self) -> &Arc<CredentialManager> {
        &self.credentials
    }

    pub fn extensions(&self) -> &BundleExtensions {
        &self.versions.latest().extensions
    }

    pub fn sandbox(&self) -> &Arc<Sandbox> {
        self.sandbox
            .get_or_init(|| Arc::new(Sandbox::for_bundle(self.bundle().root())))
    }

    pub fn telemetry_sink(&self) -> Arc<dyn TelemetrySink> {
        Arc::clone(&self.sink) as Arc<dyn TelemetrySink>
    }

    /// Writes every trim, every prompt refused as too long, and the waits, fallbacks and refusals
    /// of the lanes built from here on, to stderr too, scrubbed. For a daemon, whose stderr is its
    /// log; in a chat it is the person's terminal.
    pub fn log_provider_events(&self) {
        self.logs_providers.store(true, Ordering::SeqCst);
    }

    fn log_sink(&self) -> Arc<dyn TelemetrySink> {
        log_sink(&self.sink, &self.logs_providers, &self.redactor)
    }

    fn turn_sink(&self) -> TurnSink {
        TurnSink {
            sink: Arc::clone(&self.sink),
            log: self.log_sink(),
        }
    }

    /// Opt a synthetic fixture into observing attributes in memory, never on disk.
    #[cfg(feature = "test-telemetry")]
    pub fn capture_test_telemetry(&self) {
        self.sink.capture_test_telemetry();
    }

    /// Recent event summaries, or the bounded fixture probe when explicitly enabled.
    pub fn telemetry(&self) -> Vec<TelemetryEvent> {
        self.sink.events()
    }

    fn runtime_introspection(&self) -> RuntimeIntrospection {
        let configured_senses = self
            .bundle()
            .agent
            .senses
            .iter()
            .map(|(k, v)| (k.clone(), v.enabled))
            .collect();
        RuntimeIntrospection {
            agent_name: self.bundle().agent.name.clone(),
            lanes: Some(hands::self_facts::LanesNow(Arc::clone(&self.live_lanes))),
            configured_senses,
            habit_runner: self.habit_runner_slot.clone(),
        }
    }

    fn ensure_state(&self) -> Result<&Arc<SharedState>> {
        if let Some(s) = self.state.get() {
            return Ok(s);
        }
        let _init = self
            .state_init
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(s) = self.state.get() {
            return Ok(s);
        }
        let mut arc = ArcStore::open_bundle(self.bundle().root())?;
        if let Some(on_trial) = &self.on_trial {
            arc = arc.with_trial(Arc::clone(on_trial));
        }
        let arc = Arc::new(arc);
        // Before anything is made here, so a copied database's rows aren't taken for this one's.
        let machine = self.machine.clone();
        if let Some(machine) = machine.or_else(|| ouro_core::turn::local_machine_id().ok()) {
            arc.set_machine(&machine)?;
        }
        // Before any sense connects and asks what may be sent again.
        arc.restore_given_up()?;
        self.mcp_tools.set_store(&arc);
        let _ = (self.background).set(self.cost_ledger(&arc, costs::BACKGROUND));
        self.sink
            .attach(surface_usage::UsageLedger::new(Arc::clone(&arc)));
        if let Err(error) = arc.observe_runtime_version(
            self.bundle().root(),
            ENGINE_VERSION,
            &ouro_core::build::identity(),
        ) {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "runtime_version_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", error.to_string()),
            );
        }

        let exporter = Arc::new(DebouncedSnapshotExporter::new(
            (*arc).clone(),
            self.bundle().root(),
            DEFAULT_SNAPSHOT_DEBOUNCE_MS,
            ExportOptions {
                prune_stale: true,
                require_state_ignored: false,
            },
            Arc::clone(&self.clock),
        ));
        let files = ouro_hands::Place::new(
            &self.workspace_root,
            self.bundle().root(),
            Some(Arc::clone(&arc)),
        );
        let dirty_exporter = Arc::clone(&exporter);
        let on_write: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_exporter.mark_dirty();
        });
        let extensions = Arc::clone(&self.versions.latest().extensions);
        let (built_tools, jobs) = build_base_tools_with_credentials(
            BaseToolsSpec {
                bundle_root: self.bundle().root(),
                desk_home: self.desk_home.clone().map(|home| {
                    let versions = Arc::clone(&self.versions);
                    Arc::new(move || versions.latest().bundle.agent.desk.then(|| home.clone()))
                        as hands::tools::DeskHome
                }),
                workspace_root: &self.workspace_root,
                store: Arc::clone(&arc),
                sandbox: Arc::clone(self.sandbox()),
                clock: Arc::clone(&self.clock),
                redactor: Arc::clone(&self.redactor),
                on_arc_write: Some(on_write),
                sense_host: Arc::clone(&self.sense_host),
                skills: Arc::new(extensions.skills.clone()),
                mcp_tools: Arc::clone(&self.mcp_tools),
                event_relay: senses::events::Relay::of(self),
                reader: Some(Arc::new(hands::memory_reader::MemoryReader::new(
                    lane_sampler(
                        &self.live_lanes,
                        &self.lanes,
                        &self.background,
                        self.telemetry_sink(),
                    ),
                    self.telemetry_sink(),
                ))),
                runtime_info: self.runtime_introspection(),
                session_locks: Arc::clone(&self.session_locks),
                steering: Some(Arc::clone(&self.steering)),
                copies: Arc::clone(&self.copies),
                extra: self.extra_tools.clone(),
                messages_home: self.messages_home.clone(),
                wakes: Arc::clone(&self.wakes),
                apart: Some(
                    self.commands_apart
                        .for_tools(self.bundle().root(), Arc::clone(&arc)),
                ),
            },
            Some(Arc::clone(&self.credentials)),
        );
        // Reconcile orphaned background jobs and interrupted sub-agents on first live boot.
        let _ = jobs.reconcile();
        let _ = DaemonSubagentSpawner::reconcile_interrupted(&arc);
        let base_tools = self.custom_tools.clone().unwrap_or(built_tools);
        let reader = || {
            Arc::new(hands::memory_reader::MemoryReader::new(
                lane_sampler(
                    &self.live_lanes,
                    &self.lanes,
                    &self.background,
                    self.telemetry_sink(),
                ),
                self.telemetry_sink(),
            ))
        };
        let (picker, lister) = (reader(), reader());
        let runner = Arc::new(LiveHabitRunner {
            picker: Arc::clone(&picker),
            versions: Arc::clone(&self.versions),
            instructions: Arc::clone(&self.instructions),
            store: Arc::clone(&arc),
            clock: Arc::clone(&self.clock),
            redactor: Arc::clone(&self.redactor),
            sink: Arc::clone(&self.sink),
            logs: Arc::clone(&self.logs_providers),
            policy: self.policy.clone(),
            session_locks: Arc::clone(&self.session_locks),
            lanes: Arc::clone(&self.lanes),
            base_tools: Arc::downgrade(&base_tools),
            exporter: Arc::downgrade(&exporter),
            steering: Arc::clone(&self.steering),
            copies: Arc::clone(&self.copies),
            files: self.custom_tools.is_none().then(|| files.clone()),
            sense_host: Arc::clone(&self.sense_host),
        });
        self.habit_runner_slot.set(runner);
        let shared = Arc::new(SharedState {
            picker,
            lister,
            files,
            arc,
            jobs,
            exporter,
            base_tools,
        });
        // Under the watcher's lock, which `refresh_bundle` holds while it syncs a reload, so
        // whichever of the two syncs runs second copies the newest habits. Sync before publishing
        // `self.state` so no concurrent caller observes the store before initial habits are synced.
        {
            let _watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
            self.sync_habit_store(&shared, self.bundle());
            let _ = self.state.set(shared);
        }
        self.state
            .get()
            .ok_or_else(|| DaemonError::ControlApi("daemon state initialization race".into()))
    }

    /// Copies the bundle's valid `habits/*.md` definitions, and the built-in heartbeat and AX review
    /// unless the bundle has its own (and, with a `friends` server, friends' reflect
    /// habits, [`friends_living::HABITS`]), into the store the scheduler reads, and
    /// retires each habit synced from a file that is gone or no longer defines a habit
    /// ([`heart::scheduler::retire_removed_habits`]), so it stops running. Habits saved any other way
    /// stay as they are.
    fn sync_habit_store(&self, state: &SharedState, bundle: &Bundle) {
        let store = &state.arc;
        let mut habits: Vec<HabitInput> = bundle
            .habits
            .iter()
            .map(|h| HabitInput {
                file: h.file.clone(),
                title: h.title.clone(),
                cadence: h.cadence.clone(),
                last_run: h.last_run.clone(),
                status: h.status.clone(),
                frontmatter: h.frontmatter.clone(),
                body: h.body.clone(),
            })
            .collect();
        let stored = |file: &str| {
            let id = file.trim_end_matches(".md");
            store.get_record(ouro_arc::KIND_HABITS, id).ok().flatten()
        };
        // A built-in habit first runs one rhythm after it was first stored, so keep that time.
        let since = |file: &str, now: String| {
            stored(file)
                .and_then(|r| r.body.get("lastRun")?.as_str().map(String::from))
                .unwrap_or(now)
        };
        // A `heartbeat.md` with no frontmatter sets no rhythm, so the built-in one stands.
        habits.retain(|h| h.file != HEARTBEAT_FILE || !h.frontmatter.is_empty());
        let saved_its_own = stored(HEARTBEAT_FILE)
            .is_some_and(|r| heart::scheduler::synced_habit_file(&r).is_none());
        if !saved_its_own && !habits.iter().any(|h| h.file == HEARTBEAT_FILE) {
            let now = format_utc_iso8601(self.clock.now_ms());
            habits.push(built_in_habit(
                HEARTBEAT_FILE,
                "Heartbeat",
                ("cadence", "30m"),
                Some(since(HEARTBEAT_FILE, now)),
                include_str!("heartbeat.md").into(),
            ));
        }
        if !habits.iter().any(|h| h.file == AX_REVIEW_FILE) {
            // Its first review falls a week after the ledger started counting.
            let counting_since = surface_usage::ledger_since(store)
                .ok()
                .flatten()
                .unwrap_or_else(|| ouro_arc::day_from_ms(self.clock.now_ms()));
            habits.push(built_in_habit(
                AX_REVIEW_FILE,
                "AX review",
                ("cadence", "weekly"),
                Some(format!("{counting_since}T00:00:00Z")),
                include_str!("ax_review.md").replace("{agent}", &bundle.agent.name),
            ));
        }
        if self.mcp_tools.has_server(friends_living::FRIENDS_SERVER) {
            let today = ouro_arc::day_from_ms(self.clock.now_ms());
            for (file, title, key, rhythm, body) in friends_living::HABITS {
                if habits.iter().any(|h| h.file == file) {
                    continue;
                }
                let last_run =
                    (key == "cadence").then(|| since(file, format!("{today}T00:00:00Z")));
                habits.push(built_in_habit(
                    file,
                    title,
                    (key, rhythm),
                    last_run,
                    body.into(),
                ));
            }
        }
        let failed = |e: ouro_arc::ArcError| {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "habit_sync_failed",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", e.to_string()),
            );
        };
        let receipt = match store.sync_habits(&habits) {
            Ok(receipt) => receipt,
            Err(e) => return failed(e),
        };
        let anchored = match store.anchor_first_habit_due(self.clock.now_ms()) {
            Ok(count) => count,
            Err(e) => return failed(e),
        };
        let retired = heart::scheduler::retire_removed_habits(store, &habits, &receipt.skipped)
            .unwrap_or_else(|e| {
                failed(e);
                Vec::new()
            });
        for habit in &retired {
            self.sink.emit(
                TelemetryEvent::new("daemon", "habit_retired", Level::Info, self.clock.now_ms())
                    .attr("habit_id", habit.id.as_str())
                    .attr("source", habit.source.as_str())
                    .attr("reason", habit.reason),
            );
        }
        if receipt.inserted + receipt.updated > 0 || anchored > 0 || !retired.is_empty() {
            state.exporter.mark_dirty();
        }
    }

    /// The agent's other copies, when its bundle is synced.
    pub fn copies(&self) -> Option<&heart::copies::Copies> {
        self.copies.get().map(Arc::as_ref)
    }

    /// Tells the scheduler about the agent's other copies.
    pub fn set_copies(&self, copies: Arc<heart::copies::Copies>) {
        let told = Arc::downgrade(&copies);
        self.mcp_tools.on_desk_change(Box::new(move || {
            if let Some(copies) = told.upgrade().filter(|copies| copies.cards_news()) {
                copies.kick();
            }
        }));
        let _ = self.copies.set(copies);
    }

    pub fn arc_store(&self) -> Result<ArcStore> {
        Ok((*self.ensure_state()?.arc).clone())
    }

    pub fn job_manager(&self) -> Result<Arc<JobManager>> {
        Ok(Arc::clone(&self.ensure_state()?.jobs))
    }

    /// Runs one tool call on its own, outside any turn and with no model, as `trust` in
    /// `session`. It meets the policy a turn's call would: one the policy would hold for
    /// approval is refused, since no one is there to approve it.
    pub(crate) fn run_tool_unattended(
        &self,
        session: &str,
        trust: Trust,
        call: &ouro_core::ToolCall,
        action_key: Option<String>,
    ) -> Result<ouro_core::ToolOutcome> {
        let granted = match self.clears_unattended(trust, call)? {
            Ok(granted) => granted,
            Err(why) => return Ok(ouro_core::ToolOutcome::error(why)),
        };
        let tools = self.live_tools(self.ensure_state()?);
        let ctx = ToolContext {
            bundle_id: self.bundle().agent.name.clone(),
            session_id: session.into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key,
            room_bytes: None,
        };
        let handle = CancelToken::new().for_call(granted);
        Ok(tools.execute_cancellable(call, &ctx, &handle))
    }

    /// Whether the policy lets `call` run with no one here: `Ok(granted)` when it does, `granted`
    /// when that took a standing grant ([`CancelToken::is_granted`]), else why it won't.
    pub(crate) fn clears_unattended(
        &self,
        trust: Trust,
        call: &ouro_core::ToolCall,
    ) -> Result<std::result::Result<bool, String>> {
        let desc = self
            .live_tools(self.ensure_state()?)
            .descriptors()
            .into_iter()
            .find(|d| d.name == call.name);
        let now_ms = self.clock.now_ms();
        Ok(
            match self.policy.evaluate(desc.as_ref(), call, trust, now_ms) {
                ouro_core::policy::PolicyDecision::Allow => Ok(desc.is_some_and(|d| d.confirm)),
                ouro_core::policy::PolicyDecision::RequireApproval => Err(format!(
                    "`{}` needs approval, and no one is here to give it",
                    call.name
                )),
                ouro_core::policy::PolicyDecision::Deny(why) => Err(why),
            },
        )
    }

    /// Makes a call another of the agent's machines left for this one. The policy there let it
    /// through.
    pub(crate) fn call_for_another(
        &self,
        call: &heart::copies::Call,
    ) -> std::result::Result<String, String> {
        if call.tool == heart::copies::For::ContactCards {
            let cards = self.contact_cards(&call.input);
            return cards.unwrap_or_else(|| Err("no family member's contacts are here".into()));
        }
        let session = if call.tool == heart::copies::For::SentMessageStatus {
            heart::copies::from_abroad(&call.session)
                .ok_or("status lookup did not name the original sending chat")?
        } else {
            &call.session
        };
        // Nobody here has seen that chat, so what isn't said of it stays unknown.
        let mut input = call.input.clone();
        let read_by =
            (input.as_object_mut()).and_then(|i| i.remove(proprioception::shown::READ_BY));
        let read_by = read_by.and_then(|who| serde_json::from_value::<Vec<String>>(who).ok());
        self.steering.note_read_by(session, read_by);
        let ctx = ToolContext {
            bundle_id: self.bundle().agent.name.clone(),
            session_id: session.into(),
            trust: call.trust,
            approved: true,
            subagent_depth: 0,
            action_key: Some(call.id.clone()),
            room_bytes: None,
        };
        let made = ouro_core::ToolCall {
            id: call.id.clone(),
            name: call.tool.tool().into(),
            input,
        };
        let state = self.ensure_state().map_err(|e| e.to_string())?;
        let out = state.base_tools.execute(&made, &ctx);
        if out.is_error {
            Err(out.content)
        } else {
            Ok(out.content)
        }
    }

    /// The base tools a child can be given, without turn-local tools like rest and find_tools.
    pub fn tool_descriptors(&self) -> Result<Vec<ouro_core::ToolDescriptor>> {
        let mut descs = self.ensure_state()?.base_tools.descriptors();
        sort_tool_descriptors(&mut descs);
        Ok(descs)
    }

    pub fn mark_snapshots_dirty(&self) {
        if let Some(s) = self.state.get() {
            s.exporter.mark_dirty();
        }
    }

    /// Picks up what a turn edited, so a plugin it named downloads before the next one, and writes
    /// what changed out as files when no daemon loop is there to
    /// ([`Self::flush_snapshots_if_due`]). In the daemon a turn leaves that: the export reads
    /// every record, and the turn's session would wait for it.
    fn after_turn(&self) {
        self.refresh_bundle();
        if !self.serves.load(Ordering::SeqCst) {
            let _ = self.flush_snapshots_if_due();
        }
    }

    pub fn flush_snapshots_if_due(&self) -> Result<Option<ExportReceipt>> {
        self.sink.flush();
        match self.state.get() {
            Some(s) => Ok(s.exporter.flush_if_due()?),
            None => Ok(None),
        }
    }

    pub fn flush_snapshots_now(&self) -> Result<Option<ExportReceipt>> {
        self.sink.flush();
        match self.state.get() {
            Some(s) => Ok(s.exporter.flush_now()?),
            None => Ok(None),
        }
    }

    pub fn export_snapshots(&self, options: ExportOptions) -> Result<ExportReceipt> {
        let arc = self.arc_store()?;
        Ok(export_snapshots_with_options(
            &arc,
            self.bundle().root(),
            options,
        )?)
    }

    /// Builds the executor for `lane` using the daemon's credential manager, Copilot token
    /// exchange, and opt-in single-lane `providerFallback` chain.
    pub fn build_lane_executor(
        &self,
        lane: LaneName,
        lookup: &CredentialLookup,
    ) -> Result<Arc<dyn ModelExecutor>> {
        // A lane built later (see `lane_executors_for`) looks its credential up the same way.
        *self
            .lane_lookup
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some(providers::lookup_without_inline(lookup));
        let transport: Arc<dyn HttpTransport> =
            Arc::new(UreqTransport::new(&TransportConfig::default()));
        build_lane_executor(
            &self.bundle().agent,
            lane,
            &self.credentials,
            lookup,
            transport,
            Arc::clone(&self.clock),
            self.log_sink(),
        )
    }

    /// Starts serving without waiting for stored credentials. A turn waits to start while the
    /// store can't be read, and gets the provider error if its lane cannot be built; other lanes
    /// and the sense host do not depend on that lookup.
    pub fn deferred_lane_executor(
        &self,
        lane: LaneName,
        lookup: &CredentialLookup,
    ) -> Arc<dyn ModelExecutor> {
        *self
            .lane_lookup
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some(providers::lookup_without_inline(lookup));
        self.make_deferred_executor(lane, lookup)
    }

    /// How this daemon's lanes look up stored credentials; `None` when none of them does, as with
    /// `--synthetic`.
    fn stored_lookup(&self) -> Option<CredentialLookup> {
        self.lane_lookup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn make_deferred_executor(
        &self,
        lane: LaneName,
        lookup: &CredentialLookup,
    ) -> Arc<dyn ModelExecutor> {
        self.lane_sign_ins()
            .deferred_executor_for(lane, &self.live_lanes().agent, lookup)
    }

    fn open_arc_readonly(&self) -> Result<Option<ArcStore>> {
        if let Some(s) = self.state.get() {
            return Ok(Some((*s.arc).clone()));
        }
        let db = bundle_db_path(self.bundle().root());
        Ok(ArcStore::open_for_status(&db)?)
    }

    pub fn is_paused(&self) -> bool {
        self.open_arc_readonly()
            .ok()
            .flatten()
            .and_then(|arc| arc.flag(PAUSE_CONTROL_FLAG).ok())
            .or_else(|| ouro_arc::pause_beside_db(self.bundle().root()))
            .unwrap_or(false)
    }

    pub fn is_sense_paused(&self, sense_id: &str) -> bool {
        let key = format!("{PAUSE_CONTROL_FLAG}:{sense_id}");
        self.open_arc_readonly()
            .ok()
            .flatten()
            .and_then(|arc| arc.flag(&key).ok())
            .unwrap_or(false)
    }

    pub fn set_paused(&self, paused: bool) -> Result<bool> {
        let arc = self.arc_store()?;
        arc.set_flag(PAUSE_CONTROL_FLAG, paused, self.clock.now_ms())?;
        Ok(paused)
    }

    /// [`Self::set_paused`] for a process beside the daemon. When another holds the database, as
    /// a daemon frozen mid-write does, the choice is saved beside it, where the daemon reads it
    /// before it sends anything unprompted. A daemon already asked, at `asked_at`, may have made
    /// the change itself, or a later one, which then stands. Returns whether the agent is now as
    /// asked.
    pub fn save_pause(&self, paused: bool, asked_at: Option<u64>) -> Result<bool> {
        let now = self.clock.now_ms();
        let saved = match asked_at {
            None => self.set_paused(paused),
            Some(at) => self
                .arc_store()
                .and_then(|arc| Ok(arc.set_flag_if_newer(PAUSE_CONTROL_FLAG, paused, at)?)),
        };
        match saved {
            Err(DaemonError::Arc(e)) if e.is_busy() => {
                let at = asked_at.unwrap_or(now);
                ouro_arc::save_pause_beside_db(self.bundle().root(), paused, at)?;
            }
            saved => {
                saved?;
            }
        }
        Ok(self.is_paused() == paused)
    }

    pub fn set_sense_paused(&self, sense_id: &str, paused: bool) -> Result<bool> {
        if sense_id.trim().is_empty() || sense_id == "*" {
            return self.set_paused(paused);
        }
        let arc = self.arc_store()?;
        let key = format!("{PAUSE_CONTROL_FLAG}:{sense_id}");
        arc.set_flag(&key, paused, self.clock.now_ms())?;
        Ok(paused)
    }

    pub fn inspect(&self) -> Value {
        let b = self.bundle();
        let lane = |l: LaneName| {
            let lane = b.agent.lane(l);
            json!({
                "provider": lane.provider,
                "model": lane.model,
                "max_tokens": lane.max_tokens,
                "effort": lane.effort,
                "thinking": lane.thinking,
                "complete": lane.is_complete(),
            })
        };
        let mut all_skills: Vec<String> = self.extensions().skill_names();
        for s in &b.skills {
            if !all_skills.contains(&s.name) {
                all_skills.push(s.name.clone());
            }
        }
        all_skills.sort();
        let plugins: Vec<Value> = self
            .extensions()
            .plugins
            .iter()
            .map(|p| {
                json!({
                    "name": p.name,
                    "version": p.version,
                    "skills": p.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
                    "mcp_servers": p.mcp_servers.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({
            "agent": b.agent.name,
            "engine_marker": b.meta.as_ref().and_then(|m| m.engine.clone()),
            "lanes": {"outward": lane(LaneName::Outward), "inner": lane(LaneName::Inner)},
            "senses": b.agent.enabled_senses(),
            "psyche": b.psyche.iter().map(|p| p.name).collect::<Vec<_>>(),
            "habits": b.habits.iter().map(|h| h.title.clone()).collect::<Vec<_>>(),
            "skills": all_skills,
            "plugins": plugins,
            "tasks": b.tasks,
            "diagnostics": b.diagnostics(),
        })
    }

    pub fn status(&self) -> Result<Value> {
        self.status_with_host(None)
    }

    /// What the daemon knows in memory is always here. A value whose read the status budget
    /// stopped is null (`last_inbound_ms` is left out, as null says nobody wrote), and
    /// `state.unread` names it.
    pub fn status_with_host(&self, sense_host: Option<&Host>) -> Result<Value> {
        let _budget = ouro_arc::ReadBudget::enter(ouro_arc::DAEMON_STATUS_READ_LIMIT, || false);
        let mut unread = Unread::default();
        let attached = if sense_host.is_none() {
            self.sense_host()
        } else {
            None
        };
        let effective_host = sense_host.or(attached.as_ref());
        let db = bundle_db_path(self.bundle().root());
        let store = unread.note("db_present", self.report_store())?;
        let records = match &store {
            Some(Some(arc)) => {
                let mut counts = serde_json::Map::new();
                for kind in TYPED_KINDS {
                    let count = unread.note(&format!("records.{kind}"), arc.count(kind))?;
                    if count.is_none() {
                        unread.leave("records");
                    }
                    counts.insert((*kind).to_string(), json!(count));
                }
                Some(counts)
            }
            Some(None) => Some(serde_json::Map::new()),
            None => {
                unread.leave("records");
                None
            }
        };
        let now_ms = self.clock.now_ms();
        let pending_approvals = unread.ask("pending_approvals", &store, 0, |arc| {
            Ok(arc.list_approvals(Some(now_ms))?.len())
        })?;
        let running_jobs = unread.ask("running_jobs", &store, 0, ArcStore::running_job_count)?;
        // When a person last messaged the agent (null: nobody has), left out when unreadable.
        let mut last_inbound_error = None;
        let last_inbound = unread.ask(
            "last_inbound_ms",
            &store,
            Some(Value::Null),
            |arc| match arc.last_person_inbound_ms() {
                Err(stopped @ ouro_arc::ArcError::ReadStopped { .. }) => Err(stopped),
                Ok(at) => Ok(Some(json!(at))),
                Err(error) => {
                    last_inbound_error = Some(error.to_string());
                    Ok(None)
                }
            },
        )?;
        let paused = unread.ask("paused", &store, false, |arc| arc.flag(PAUSE_CONTROL_FLAG))?;
        let mut sense_pauses = BTreeMap::new();
        if paused != Some(true) {
            for name in self.bundle().agent.senses.keys() {
                let flag = unread.ask("senses.paused", &store, false, |arc| {
                    arc.flag(&format!("{PAUSE_CONTROL_FLAG}:{name}"))
                })?;
                sense_pauses.insert(name.as_str(), flag);
            }
        }
        let waiting_for_home = match self.copies() {
            Some(copies) => {
                // A habit whose due time the budget stopped is left out of the list, not an error.
                let waiting = copies
                    .waiting()
                    .and_then(|waits| ouro_arc::ReadBudget::stopped().map_or(Ok(waits), Err));
                Some(unread.note("waiting_for_home", waiting)?)
            }
            None => None,
        };
        let habit_copy_waits = match self.copies() {
            Some(copies) => Some(unread.note("habit_copy_waits", copies.habit_waits())?),
            None => None,
        };
        let recent_turn_failures =
            imessage_health::recent_turn_failures(&db, self.clock.now_ms(), &self.redactor);
        if recent_turn_failures["error"].is_string()
            && let Some(stopped) = ouro_arc::ReadBudget::stopped()
        {
            unread.note::<()>("recent_turn_failures", Err(stopped))?;
        }
        let snapshot_dirty = self.state.get().is_some_and(|s| s.exporter.is_dirty());
        let sound = !self.bundle().has_errors();
        let ready = sound && unread.why.is_none();
        let status_label = if unread.why.is_some() {
            "partial"
        } else if !sound {
            "needs_attention"
        } else if paused == Some(true) {
            "paused"
        } else {
            "ready"
        };
        let message = if let Some(why) = &unread.why {
            format!(
                "Agent `{}` was only partly read: {why}. Not read: {}.",
                self.bundle().agent.name,
                unread.parts.join(", ")
            )
        } else if ready {
            format!(
                "Agent `{}` is {status_label} ({} pending approval(s), {} running job(s)).",
                self.bundle().agent.name,
                pending_approvals.unwrap_or(0),
                running_jobs.unwrap_or(0)
            )
        } else {
            format!(
                "Agent `{}` has blocking bundle diagnostics; run doctor.",
                self.bundle().agent.name
            )
        };
        let running_habits = self.running_habits();
        let shared = providers::backups_on_the_same_sign_in(&self.bundle().agent);
        let message = shared
            .iter()
            .fold(message, |m, s| format!("{m} {}.", s.says()));
        let mut status = json!({
            "status": status_label,
            "message": message,
            "engine": installation::current(),
            // Whether a newer release installs at a lull: only a Mac's launchd runs the job.
            "auto_update": match (cfg!(target_os = "macos"), self.bundle().agent.auto_update) {
                (false, _) => "unsupported",
                (true, true) => "on",
                (true, false) => "off",
            },
            "agent": self.bundle().agent.name,
            "ready": ready,
            "paused": paused,
            "diagnostics": counts(self.bundle().diagnostics()),
            "state": {"db_present": store.as_ref().map(Option::is_some), "records": records},
            "lanes_complete": {
                "outward": self.bundle().agent.outward.is_complete(),
                "inner": self.bundle().agent.inner.is_complete(),
            },
            "credentials_held": self.credentials.held_providers(),
            "vault_instead": self.credentials.vault_instead(),
            "sign_ins": self.credentials.sign_ins(self.clock.now_ms()),
            "credential_waits": self.credentials.credential_waits(self.clock.now_ms()),
            "skills_count": self.extensions().skill_names().len(),
            "plugins_count": self.extensions().plugins.len(),
            "plugins": self.extensions().plugins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            "pending_approvals": pending_approvals,
            "running_jobs": running_jobs,
            "snapshot_dirty": snapshot_dirty,
            "senses": sense_bridge::senses_with_pauses(self, effective_host, paused, |name| sense_pauses.get(name).copied().flatten()),
            "mcp_servers": self.mcp_tools.status_snapshot(),
            "active_turns": self.active_turns(effective_host),
            "habit_workers": self.habit_runs.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            "habits_after_person": self.habits_after_person.lock().unwrap_or_else(PoisonError::into_inner).keys().collect::<Vec<_>>(),
            "habits_held_since_ms": self.habits_after_person.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            "running_habits": running_habits,
            "running_habits_elsewhere": self.copies().map(|c| c.running_habits()).unwrap_or_default(),
            "habit_process_waits": self.habits_in_doubt(),
            "scheduler_tick_ms": self.scheduler_tick_ms.load(Ordering::Relaxed),
            "recent_turn_failures": recent_turn_failures,
        });
        if !shared.is_empty() {
            status["backups_share_sign_in"] = json!(shared);
        }
        if let Some(why) = unread.why {
            status["state"]["read_error"] = json!(why);
            status["state"]["unread"] = json!(unread.parts);
        }
        if let Some(waiting) = waiting_for_home {
            status["waiting_for_home"] = json!(waiting);
        }
        if let Some(waits) = habit_copy_waits {
            status["habit_copy_waits"] = json!(waits);
        }
        if let Some(copies) = self.copies() {
            status["habit_copies_take_ms"] = json!(copies.habits_take_ms());
        }
        if let Some(at) = last_inbound.flatten() {
            status["last_inbound_ms"] = at;
        }
        if let Some(error) = last_inbound_error {
            status["last_inbound_error"] = json!(error);
        }
        self.add_last_interruption(&mut status);
        #[cfg(windows)]
        {
            let waiting = self.foreground_exits.sessions();
            if !waiting.is_empty() {
                status["waiting_for_foreground_exit"] = json!(waiting);
            }
        }
        (status["can_answer"], status["cannot_answer"]) = if sound {
            self.live_lanes()
                .can_answer()
                .told(self.clock.now_ms(), |why| self.redactor.redact(why))
        } else {
            (json!(false), json!({"reason": "bundle"}))
        };
        Ok(status)
    }

    pub fn doctor(&self) -> Value {
        self.doctor_with_status(None)
    }

    pub(crate) fn running_habits(&self) -> Vec<String> {
        self.session_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, lock)| lock.try_lock().is_err())
            .filter_map(|(session, _)| session.strip_prefix("habit:").map(str::to_string))
            .collect()
    }

    /// Doctor using the running daemon's status when read from a separate CLI process.
    pub fn doctor_with_status(&self, status: Option<&Value>) -> Value {
        self.doctor_beside(status, &[])
    }

    /// [`Self::doctor_with_status`], when the daemon that runs the agent is another build that
    /// `has` these plugins loaded: this build lacking its own copy of one isn't a fault yet.
    pub fn doctor_beside(&self, status: Option<&Value>, has: &[&str]) -> Value {
        let mut diagnostics = self.bundle().diagnostics().to_vec();
        let plugin_problems = self.extensions().plugin_problems_beside(has);
        diagnostics.extend(plugin_problems.iter().map(|why| {
            Diagnostic::new(
                Severity::Error,
                "plugin_not_loaded",
                why.clone(),
                RepairActor::AgentRunnable,
                "wait if it is downloading; otherwise fix what it names",
            )
        }));
        // Doctor's own finding, and never the bundle's: an error there stops every turn.
        let friends = ouro_core::friend_files::read_friends(&self.bundle().root().join("friends"));
        diagnostics.extend(friends.iter().filter_map(|(path, record)| {
            let why = record.as_ref().err()?;
            let file = path.file_name()?.to_string_lossy();
            Some(Diagnostic::new(
                Severity::Error,
                "friend_file_unusable",
                format!("the agent can't tell who friends/{file} is, so that person counts as a stranger: {why}"),
                RepairActor::AgentRunnable,
                format!("read friends/{file} and its git history, and write it back as one whole record; where the copies disagree, keep the lower access and leave the key out"),
            ))
        }));
        let read: Vec<(String, ouro_sense_host::friends::FriendRecord)> = (friends.into_iter())
            .filter_map(|(path, record)| {
                let file = path.file_name()?.to_string_lossy().into_owned();
                Some((file, serde_json::from_value(record.ok()?).ok()?))
            })
            .collect();
        for (i, (file, friend)) in read.iter().enumerate() {
            for (other_file, other) in &read[i + 1..] {
                let kinds = ouro_sense_host::friends::shared_senders(friend, other);
                if kinds.is_empty() {
                    continue;
                }
                let kinds = kinds.into_iter().collect::<Vec<_>>().join(" and ");
                // Never an error: the lower access already applies, and a line that an update turns
                // red has the update put back.
                diagnostics.push(Diagnostic::new(
                    Severity::Warning,
                    "friends_share_a_sender",
                    format!("friends/{file} and friends/{other_file} both have the same {kinds} id, so whoever writes or calls from it gets the lower access of the two, and none if either is revoked"),
                    RepairActor::AgentRunnable,
                    "a group's id (a chat, a team, a mailing list) belongs in both files, so leave it. Take an id out of a file only when the two files and their git history show it is the other person's; otherwise leave both, since the lower access already applies. If both files are one person, put every id of both, group ids too, in the file you keep, with the lower access",
                ));
            }
        }
        let mut checks = vec![
            json!({"check": "bundle_loads", "ok": true}),
            json!({"check": "outward_lane_complete", "ok": self.bundle().agent.outward.is_complete()}),
            json!({"check": "inner_lane_complete", "ok": self.bundle().agent.inner.is_complete()}),
            json!({"check": "no_blocking_diagnostics", "ok": !self.bundle().has_errors()}),
            json!({"check": PLUGIN_CHECK, "ok": plugin_problems.is_empty()}),
        ];
        // What turns will run: a broken `hooks.json` stops every turn.
        let hooks = match self.load_hooks() {
            Ok((hooks, skipped)) => {
                checks.push(json!({"check": "hooks_load", "ok": skipped.is_empty()}));
                diagnostics.extend(skipped.iter().map(|(plugin, error)| {
                    Diagnostic::new(
                        Severity::Error,
                        "plugin_hooks_skipped",
                        format!(
                            "plugin `{plugin}` is on, but turns run without its hooks: {error}"
                        ),
                        RepairActor::AgentRunnable,
                        format!(
                            "fix or reinstall `{plugin}`; its hooks run again from the next turn"
                        ),
                    )
                }));
                let skipped: Vec<Value> = skipped
                    .into_iter()
                    .map(|(plugin, error)| json!({"plugin": plugin, "error": error}))
                    .collect();
                json!({"count": hooks.len(), "notes": hooks.notes(), "skipped_plugins": skipped})
            }
            Err(e) => {
                checks.push(json!({"check": "hooks_load", "ok": false}));
                json!({"error": e.to_string()})
            }
        };

        let attached_host = self.sense_host();
        let imessage_report = imessage_health::check_bundle_imessage_health(
            self.bundle(),
            attached_host.as_ref(),
            &self.redactor,
        );
        let imessage_health_json = if let Some(report) = imessage_report {
            let healthy = report.diagnostics.is_empty();
            checks.push(json!({"check": "imessage_sense_health", "ok": healthy}));
            diagnostics.extend(report.diagnostics.clone());
            Some(report.to_json())
        } else {
            None
        };

        let (store, habits) = match self.report_store() {
            Ok(store) => {
                let habits = store
                    .as_ref()
                    .map(|arc| {
                        heart::scheduler::check_habits(self, arc, status, self.clock.now_ms())
                    })
                    .transpose();
                (store, habits)
            }
            Err(error) => (None, Err(error)),
        };
        let mut read_error = None;
        let (cannot_run, heartbeat) = match habits {
            Ok(Some(found)) => found,
            Ok(None) => (Vec::new(), None),
            Err(error) => {
                read_error = Some(error.to_string());
                (
                    vec![Diagnostic::new(
                        Severity::Error,
                        "habits_unreadable",
                        format!("Could not read the habits: {error}"),
                        RepairActor::AgentRunnable,
                        "Check the bundle database and run doctor again",
                    )],
                    None,
                )
            }
        };
        let fault = cannot_run.iter().any(|d| d.severity == Severity::Error);
        checks.push(json!({"check": "habits_can_run", "ok": !fault}));
        diagnostics.extend(cannot_run);

        match heart::copies::loss::diagnostics(self) {
            Ok(waiting) if waiting.is_empty() => {}
            Ok(waiting) => {
                checks.push(json!({"check":"machine_work", "ok":false}));
                diagnostics.extend(waiting);
            }
            Err(error) => {
                checks.push(json!({"check":"machine_work", "ok":false}));
                diagnostics.push(Diagnostic::new(
                    Severity::Error,
                    heart::copies::loss::UNCHECKED,
                    format!("Could not check work left on other machines: {error}"),
                    RepairActor::AgentRunnable,
                    "Check the bundle database and run doctor again",
                ));
            }
        }
        let tasks = store
            .as_ref()
            .map(|arc| arc.list_scheduled_tasks())
            .transpose();
        let mut tasks = match tasks {
            Ok(Some(tasks)) => tasks,
            Ok(None) => Vec::new(),
            Err(error) => {
                let why = format!("guest_tasks: {error}");
                read_error = Some(match read_error {
                    Some(before) => format!("{before}; {why}"),
                    None => why,
                });
                checks.push(json!({"check": "guest_tasks_read", "ok": false}));
                diagnostics.push(Diagnostic::new(
                    Severity::Error,
                    "guest_tasks_unreadable",
                    format!("Could not read the guest tasks: {error}"),
                    RepairActor::AgentRunnable,
                    "Check the bundle database and run doctor again",
                ));
                Vec::new()
            }
        };
        tasks.retain(heart::scheduler::will_run_as_guest);
        let ok = checks.iter().all(|c| c["ok"] == json!(true));
        let mut out = json!({
            "ok": ok,
            "heartbeat": heartbeat,
            "checks": checks,
            "diagnostics": diagnostics,
            "plugin_diagnostics": plugin_problems,
            "skill_notes": self.extensions().skill_notes,
            "mcp_diagnostics": self.mcp_tools.diagnostics(),
            "sandbox": self.sandbox().current_capabilities().to_json(),
            "summary": counts(&diagnostics),
            "hooks": hooks,
        });
        if let Some(error) = read_error {
            out["read_error"] = json!(error);
        }
        #[cfg(windows)]
        {
            out["sandbox"]["windows"] =
                match ouro_sandbox::windows_shell_status(self.bundle().root()) {
                    Ok(status) => json!(status),
                    Err(e) => json!({"error": e.to_string()}),
                };
        }
        if let Some(health) = imessage_health_json {
            out["imessage_health"] = health;
        }
        if !tasks.is_empty() {
            out["guest_tasks"] = tasks.into_iter().map(|t| t.id).collect();
        }
        out
    }

    /// Unavailable lane credentials and models the provider's live `/models` does not offer
    /// ([`providers::model_offer_diagnostics`]). Short timeouts keep an unreachable provider from
    /// holding `doctor` up; it is skipped.
    pub fn model_offer_diagnostics(&self) -> Vec<Diagnostic> {
        let transport = Arc::new(UreqTransport::new(&TransportConfig {
            connect_timeout_ms: 5_000,
            read_timeout_ms: 10_000,
            ..TransportConfig::default()
        }));
        providers::model_offer_diagnostics(
            &ouro_core::ouro_cli::agent_word(self.bundle().root()),
            &self.bundle().agent,
            &self.credentials,
            transport,
            self.clock(),
        )
    }

    /// Checks the agent's Copilot sign-ins ([`providers::check_sign_ins`]), and names the other
    /// credentials its models use, whose end nothing says.
    pub fn check_sign_ins(&self) -> providers::CheckedSignIns {
        self.check_sign_ins_with_context(&self.sign_in_context())
    }

    /// Checks sign-ins with the supplied transport, retaining undated lane credentials.
    pub fn check_sign_ins_with_context(
        &self,
        ctx: &ouro_providers::BuildContext,
    ) -> providers::CheckedSignIns {
        let mut checked = providers::check_sign_ins(&self.credentials, ctx);
        let others = providers::undated_keys(&self.bundle().agent);
        checked.undated.extend(others);
        checked
    }

    /// Takes the vault's newer token for a sign-in that ends soon ([`providers::renew_sign_ins`]).
    pub fn renew_sign_ins(&self, take: bool) -> Vec<Value> {
        let ctx = self.asking_github(self.telemetry_sink());
        providers::renew_sign_ins(&self.credentials, &ctx, take)
    }

    /// Saves a working sign-in over a refused vault copy of it ([`providers::mend_vault_copies`]).
    pub fn mend_vault_copies(&self, save: bool) -> Vec<Value> {
        let ctx = self.asking_github(self.telemetry_sink());
        providers::mend_vault_copies(&self.credentials, &ctx, save)
    }

    /// The same short timeouts for doctor's active and backup sign-ins.
    pub fn sign_in_context(&self) -> ouro_providers::BuildContext {
        self.asking_github(Arc::new(ouro_core::telemetry::NullSink))
    }

    fn asking_github(&self, sink: Arc<dyn TelemetrySink>) -> ouro_providers::BuildContext {
        ouro_providers::BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig {
                connect_timeout_ms: 5_000,
                read_timeout_ms: 10_000,
                ..TransportConfig::default()
            })),
            clock: self.clock(),
            sink,
        }
    }

    /// Asks the agent's Copilot models with its second sign-in ([`providers::test_second_sign_in`]).
    pub fn test_second_sign_in(&self) -> Value {
        let ctx = ouro_providers::BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig {
                connect_timeout_ms: 5_000,
                read_timeout_ms: 30_000,
                ..TransportConfig::default()
            })),
            clock: self.clock(),
            sink: self.sink.clone(),
        };
        let agent = &self.bundle().agent;
        providers::test_second_sign_in(agent, &self.credentials, &ctx, &self.redactor())
    }

    /// Asks each `wanted` model in each lane's chain, live ([`providers::probe_lane_models`]):
    /// what `doctor --probe` and `models --test` run. Short timeouts keep a provider that hangs
    /// from holding it up.
    pub fn probe_lane_models(
        &self,
        wanted: &dyn Fn(LaneName, &str) -> bool,
    ) -> Vec<providers::LaneProbe> {
        let transport = Arc::new(UreqTransport::new(&TransportConfig {
            connect_timeout_ms: 5_000,
            read_timeout_ms: 30_000,
            ..TransportConfig::default()
        }));
        providers::probe_lane_models(
            &self.bundle().agent,
            wanted,
            &self.credentials,
            transport,
            self.clock(),
            Arc::new(ThreadSleeper),
            &self.redactor(),
        )
    }

    /// What each provider the lanes use lists for this agent's own credential
    /// ([`Self::provider_offer`]), in lane order. The synthetic provider lists nothing.
    pub fn provider_offers(
        &self,
    ) -> Vec<(
        String,
        std::result::Result<providers::ProviderOffer, String>,
    )> {
        let agent = &self.bundle().agent;
        let mut out: Vec<(
            String,
            std::result::Result<providers::ProviderOffer, String>,
        )> = Vec::new();
        for lane in [LaneName::Outward, LaneName::Inner] {
            let Some(provider) = agent.lane(lane).provider.clone() else {
                continue;
            };
            if provider == SYNTHETIC_PROVIDER || out.iter().any(|(p, _)| *p == provider) {
                continue;
            }
            let offer = self.provider_offer(&provider);
            out.push((provider, offer));
        }
        out
    }

    /// What `provider` lists for this agent's own credential, live ([`providers::provider_offer`]).
    pub fn provider_offer(
        &self,
        provider: &str,
    ) -> std::result::Result<providers::ProviderOffer, String> {
        let ctx = ouro_providers::BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig {
                connect_timeout_ms: 5_000,
                read_timeout_ms: 30_000,
                ..TransportConfig::default()
            })),
            clock: self.clock(),
            sink: Arc::new(ouro_core::telemetry::NullSink),
        };
        providers::provider_offer(provider, &self.credentials, &ctx, &self.redactor())
    }

    /// Moves lanes onto a new model once it answers a test request on each
    /// ([`models::switch_lanes`]). A running daemon picks the edit up from its next turn.
    pub fn switch_lanes(
        &self,
        switch: &models::Switch,
    ) -> std::result::Result<Vec<models::Moved>, models::SwitchError> {
        let transport = Arc::new(UreqTransport::new(&TransportConfig {
            connect_timeout_ms: 5_000,
            // 120 s: Copilot agent 12-22, a test request with high effort can think for a minute; guess, not measured
            read_timeout_ms: 120_000,
            ..TransportConfig::default()
        }));
        models::switch_lanes(
            self.bundle().root(),
            &self.bundle().agent,
            switch,
            &self.credentials,
            transport,
            self.clock(),
            Arc::new(ThreadSleeper),
            &self.redactor(),
            self.telemetry_sink().as_ref(),
        )
    }

    /// Asks each lane provider what it lists now and keeps the later releases of the lanes'
    /// models ([`models::newer_models`]) for [`Self::newer_model_notice`]. A provider that can't
    /// be asked leaves what was known.
    pub fn check_for_newer_models(&self) -> Vec<models::Newer> {
        let polled = self.provider_offers();
        if !polled.is_empty() && polled.iter().all(|(_, offer)| offer.is_err()) {
            return self.newer_models();
        }
        let offers: Vec<providers::ProviderOffer> =
            polled.into_iter().filter_map(|(_, o)| o.ok()).collect();
        self.set_newer_models(models::newer_models(&self.bundle().agent, &offers))
    }

    /// Keeps `newer` as the later releases on offer, and logs each (`newer_model_offered`).
    pub fn set_newer_models(&self, newer: Vec<models::Newer>) -> Vec<models::Newer> {
        let now = self.clock.now_ms();
        for n in &newer {
            self.sink.emit(
                TelemetryEvent::new("daemon", "newer_model_offered", Level::Info, now)
                    .attr("model", format!("{}/{}", n.provider, n.model)),
            );
        }
        *self
            .newer_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = newer.clone();
        newer
    }

    fn newer_models(&self) -> Vec<models::Newer> {
        self.newer_models
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Checks for later releases now and every six hours after, until the daemon is gone.
    pub fn watch_for_newer_models(daemon: std::sync::Weak<Self>) {
        // 6 h: Copilot agent 12-22, the model catalog's own refresh; guess, not measured
        let every = std::time::Duration::from_secs(6 * 60 * 60);
        while let Some(d) = daemon.upgrade() {
            d.check_for_newer_models();
            drop(d);
            std::thread::sleep(every);
        }
    }

    /// Saves the model calls of `session` and what they cost.
    fn cost_ledger(&self, arc: &Arc<ArcStore>, session: &str) -> Arc<dyn ModelCallLog> {
        costs::ledger(arc, &self.clock, self.sink.clone(), session)
    }

    /// For a Family turn: a later release of a lane's model that the agent hasn't been told
    /// of, once per model (kept in `state/models-told.json`), with the command that moves it.
    fn newer_model_notice(&self, req: &TurnRequest) -> Option<String> {
        if !req.hears_release_news() {
            return None;
        }
        let newer = self.newer_models();
        if newer.is_empty() {
            return None;
        }
        let path = self.bundle().root().join("state").join(models::TOLD_FILE);
        let mut told = models::read_told(&path);
        let fresh: Vec<&models::Newer> =
            newer.iter().filter(|n| !told.contains(&n.key())).collect();
        if fresh.is_empty() {
            return None;
        }
        told.extend(fresh.iter().map(|n| n.key()));
        if let Err(e) = models::write_told(&path, &told) {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "newer_model_told_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", e.to_string()),
            );
            return None;
        }
        Some(models::notice(&fresh))
    }

    /// Logs lane problems to stderr too, off the daemon's startup thread.
    pub fn log_lane_problems(&self) {
        let log = EchoSink::stderr(self.telemetry_sink(), Level::Warn);
        for d in self.model_offer_diagnostics() {
            log.emit(
                TelemetryEvent::new("daemon", &d.code, Level::Error, self.clock.now_ms())
                    .attr("message", d.message)
                    .attr("repair", d.repair),
            );
        }
    }

    /// Logs each `agent.json` key the engine does not read as an `agent_json_key_unread`
    /// warning, on stderr too (the daemon's log), so a setting that does nothing is seen at
    /// startup. `doctor` lists the same keys.
    pub fn log_unread_agent_json_keys(&self) {
        let log = EchoSink::stderr(self.telemetry_sink(), Level::Warn);
        for d in self
            .bundle()
            .diagnostics()
            .iter()
            .filter(|d| d.code == ouro_mind::diagnostics::codes::AGENT_JSON_KEY_UNREAD)
        {
            log.emit(
                TelemetryEvent::new(
                    "daemon",
                    "agent_json_key_unread",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("message", d.message.as_str()),
            );
        }
    }

    /// The serving binary can also run a one-command observer. Read prior jobs before
    /// binding any sense socket, which may accept a reconnect before the control server.
    #[cfg(windows)]
    pub fn observe_commands(&self) -> Result<()> {
        self.recheck_foreground()?;
        self.observe_commands.store(true, Ordering::SeqCst);
        // A reconnect can already be waiting when ControlServer starts its rechecks.
        self.serves.store(true, Ordering::SeqCst);
        Ok(())
    }

    #[cfg(windows)]
    fn recheck_foreground(&self) -> Result<()> {
        let warnings = self
            .foreground_exits
            .recheck(
                &self.bundle().root().join("state/foreground-jobs"),
                heart::copies::host_id(),
            )
            .map_err(|e| {
                DaemonError::ControlApi(format!("checking Windows foreground exits: {e}"))
            })?;
        for warning in warnings {
            self.log_sink().emit(warning);
        }
        Ok(())
    }

    #[cfg(windows)]
    fn foreground_scope(&self, session: &str) -> Option<ouro_core::ForegroundScope> {
        self.observe_commands
            .load(Ordering::SeqCst)
            .then(|| ouro_core::ForegroundScope {
                directory: self.bundle().root().join("state/foreground-jobs"),
                session: self.canonical_session(session).into_owned(),
                host: heart::copies::host_id().into(),
                log: self.log_sink(),
            })
    }

    #[cfg(windows)]
    fn admit_foreground(&self, session: &str, cancel: Option<&CancelToken>) -> Result<()> {
        self.recheck_foreground()?;
        if self.foreground_exits.sessions().contains(session) {
            // Standalone approvals have no server recheck loop. Leave the checkpoint
            // untouched and let the next invocation inspect the evidence again.
            let serving = self.serves.load(Ordering::SeqCst);
            if !serving || !self.foreground_exits.wait(session, cancel) {
                if serving && cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(TurnError::Model(ModelError::Cancelled).into());
                }
                return Err(DaemonError::ControlApi(format!(
                    "waiting for the previous Windows foreground command in {session} to exit"
                )));
            }
        }
        Ok(())
    }

    /// Ends the commands that run apart from the daemon ([`Apart`]) for a turn that is over. The
    /// others go on, and their turn waits for them ([`Self::wait_for_commands`]).
    pub(crate) fn end_unwanted_commands(&self, arc: &ArcStore) {
        for (command, asked) in Apart::all(&self.bundle().root().join(APART)) {
            let turn = arc.poll_turn_attempt(&asked.turn);
            // One that can't be read now is looked at again the next time.
            let over = turn.is_ok_and(|turn| {
                turn.is_none_or(|t| {
                    matches!(
                        t.status,
                        ouro_arc::TurnStatus::Completed | ouro_arc::TurnStatus::Abandoned
                    )
                })
            });
            if over {
                let _ = command.discard();
            }
        }
    }

    /// The commands turn `key` was cut off in that ran apart from the daemon.
    fn left_commands(&self, key: &str) -> Vec<(Apart, Asked)> {
        let mut left = Apart::all(&self.bundle().root().join(APART));
        left.retain(|(_, asked)| asked.turn == key);
        left
    }

    /// Waits for the commands in `left` that the last step in `history` still has open, and keeps
    /// their results for [`resume::find`]. A clean turn leaves that step out, so its commands are
    /// ended. `cancel` stops them too.
    fn wait_for_commands(
        &self,
        req: &TurnRequest,
        shared: &SharedState,
        key: &str,
        history: &[Message],
        left: &[(Apart, Asked)],
        cancel: &CancelToken,
    ) -> Result<()> {
        let stop = CancelToken::new();
        if req.clean_context {
            stop.cancel();
        }
        let cancel = if req.clean_context { &stop } else { cancel };
        let running = shared.arc.poll_turn_attempt(key)?;
        // Read before this check, the number is this attempt's own.
        let Some(attempt) = running
            .filter(|_| !cancel.is_abandoned())
            .map(|t| t.attempts)
        else {
            return Ok(());
        };
        let calls = resume::cut_calls(req, key, history);
        let mut open: Vec<String> = calls.iter().map(|(id, _)| id.clone()).collect();
        // An earlier attempt may have been cut off between keeping a result and what comes after.
        let mut told = resume::results_of(history, key);
        for kept in shared.arc.kept_call_results(key)? {
            open.retain(|call| kept["tool_use_id"] != **call);
            told.extend(kept["tool_use_id"].as_str().map(str::to_string));
        }
        for (command, asked) in left {
            if !req.clean_context && !open.contains(&asked.call) {
                // The agent may have been told where its full output is.
                let _ = if told.contains(&asked.call) {
                    command.remove()
                } else {
                    command.discard()
                };
                continue;
            }
            if matches!(command.stands(), Stands::Waits | Stands::Runs) {
                // A restart while it waits isn't an attempt that failed. One that has ended is no
                // wait: a turn that ends the daemon each time it goes on is still given up.
                // Unnoted, it only counts as one.
                let _ = shared.arc.note_turn_waits(key);
            }
            let guest = req.trust.is_guest();
            let (place, redactor) = (&shared.files, &self.redactor);
            let asks = &self.commands_apart.asks;
            let out = ouro_hands::wait_for(command, asked, asks, guest, cancel, place, redactor);
            if req.clean_context {
                let _ = command.discard();
                continue;
            }
            if cancel.is_abandoned() {
                // Another attempt has the turn now, and reads what this one left.
                return Ok(());
            }
            // No turn loop settles this one, so it is marked here.
            let content = match out.words.source(Some(ouro_hands::COMMAND_OUTPUT)) {
                Some(from) => ouro_core::outside::mark(from, &out.content),
                None => out.content,
            };
            let result = ContentBlock::tool_result(&asked.call, content, out.is_error);
            let result = serde_json::to_value(&result).map_err(ArcError::from)?;
            // A step's calls run in order, so those after this one never began. Kept
            // before its result: until that is kept, the next attempt comes by here again.
            let after = calls.iter().skip_while(|(id, _)| *id != asked.call).skip(1);
            // Unless their own folder shows that they did.
            let began = |id: &String| left.iter().any(|(_, asked)| asked.call == *id);
            for (id, name) in after.filter(|(id, _)| open.contains(id) && !began(id)) {
                let result = ContentBlock::not_run(id, resume::never_began(name));
                let result = serde_json::to_value(&result).map_err(ArcError::from)?;
                shared.arc.keep_call_result(key, attempt, &result)?;
            }
            shared.arc.keep_call_result(key, attempt, &result)?;
            let _ = command.remove();
        }
        Ok(())
    }

    /// At start: the turns the previous run was cut off in, ready to run again, oldest first.
    /// The scheduler runs its own again when it claims their occurrence, and each sense its own
    /// when it connects. One that can't run again is told in the log and by `doctor`. A turn whose
    /// process may still live is left [`Self::in_doubt`], and each later call looks at those again.
    /// Commands a killed daemon left running are ended first.
    pub fn interrupted_turns(&self) -> Result<Vec<TurnRequest>> {
        self.recover_turns(hands::tools::child_registry::owner_stopped)
    }

    /// [`Self::interrupted_turns`] for a daemon that is starting, which may call it again after it
    /// failed: it then finds the turns it had found before.
    pub(crate) fn turns_cut_off(&self) -> Result<Vec<TurnRequest>> {
        let found = self.interrupted_turns();
        if found.is_err() {
            *self.in_doubt.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        found
    }

    /// Whether turn `key` saved its reply before it was cut off. Running it again only hands that over.
    fn has_reply(&self, arc: &ArcStore, req: &TurnRequest, key: &str) -> Result<bool> {
        let mut history = self.load_history(&req.session)?;
        let found = resume::find(arc, req, key, &mut history, &|_| true)?;
        Ok(matches!(found, Found::Reply(_)))
    }

    /// Before anybody can answer them: the message may have been given to somebody else
    /// ([`TurnRequest::boot_id`]), and its turn is over, so nothing else looks at it at start.
    fn drop_approvals_of_earlier_boots(&self, arc: &ArcStore) -> Result<()> {
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let mut outcome = Ok(());
        for cp in arc.list_approvals(None)? {
            // One whose chat can't be read stays as it is.
            let Ok(history) = self.load_history(&cp.session_id) else {
                continue;
            };
            let Some(key) = resume::asked_in(&history, &cp.tool_call.id) else {
                continue;
            };
            // One that fails doesn't keep the others.
            let dropped = (|| -> Result<()> {
                let turn = arc.find_payload(sql, &[key])?.unwrap_or_default();
                if earlier_boot(turn["boot_id"].as_str()) {
                    drop_approval(arc, &cp)?;
                }
                Ok(())
            })();
            outcome = outcome.and(dropped);
        }
        outcome
    }

    fn recover_turns(&self, owner_stopped: impl Fn(&Value) -> bool) -> Result<Vec<TurnRequest>> {
        self.serves.store(true, Ordering::SeqCst);
        let arc = self.arc_store()?;
        // Nothing says whether the last daemon wrote out all it changed before it stopped.
        self.mark_snapshots_dirty();
        // Before any turn goes on, end the commands of a daemon that was killed: one of them may
        // still be doing what the turn would do again.
        #[cfg(windows)]
        self.recheck_foreground()?;
        let commands = self.bundle().root().join("state/foreground");
        let leftovers =
            ouro_sandbox::stop_left_behind(&commands, hands::tools::child_registry::owner_stopped);
        if leftovers.stopped > 0 {
            let now = self.clock.now_ms();
            self.sink.emit(
                TelemetryEvent::new("daemon", "left_commands_stopped", Level::Warn, now)
                    .attr("count", leftovers.stopped),
            );
        }
        ouro_sandbox::note_foreground(commands, hands::tools::child_registry::owner());
        if let Err(error) = self.drop_approvals_of_earlier_boots(&arc) {
            // A row that can't be read keeps them all, but never keeps the engine from starting.
            let now = self.clock.now_ms();
            self.sink.emit(
                TelemetryEvent::new("daemon", "approvals_not_looked_at", Level::Warn, now)
                    .attr("error", error.to_string()),
            );
        }
        let mut in_doubt = self.in_doubt.lock().unwrap_or_else(PoisonError::into_inner);
        if in_doubt.is_none() {
            Apart::tidy(&self.bundle().root().join(APART));
        }
        let left = RefCell::new(BTreeMap::new());
        let elsewhere = arc.elsewhere();
        // Nothing is given up in here, so that the agent is told of it first.
        let found = arc.recover_incomplete_where(u32::MAX, |t| {
            let cut_off = t.payload["sense_id"].is_null()
                && t.last_error.is_none()
                && in_doubt
                    .as_ref()
                    .is_none_or(|turns| turns.contains_key(&t.inbound_key));
            let gone = cut_off
                && !leftovers.blocks(&t.payload["owner"])
                && (elsewhere(t.machine_id.as_deref()) || owner_stopped(&t.payload["owner"]));
            #[cfg(windows)]
            let gone = gone
                && match self.recheck_foreground() {
                    Ok(()) => !t.payload["session"]
                        .as_str()
                        .is_some_and(|s| self.foreground_exits.sessions().contains(s)),
                    Err(error) => {
                        self.sink.emit(
                            TelemetryEvent::new(
                                "daemon",
                                "foreground_recheck_failed",
                                Level::Warn,
                                self.clock.now_ms(),
                            )
                            .attr("error", error.to_string()),
                        );
                        false
                    }
                };
            if cut_off && !gone {
                let session = t.payload["session"].clone();
                if in_doubt.is_none() {
                    let now = self.clock.now_ms();
                    self.sink.emit(
                        TelemetryEvent::new("daemon", "turn_waits_for_process", Level::Warn, now)
                            .attr("inbound_key", t.inbound_key.as_str())
                            .attr("owner_pid", t.payload["owner"]["owner_pid"].clone()),
                    );
                }
                left.borrow_mut().insert(t.inbound_key.clone(), session);
            }
            gone
        })?;
        // A turn an earlier process left failed is run by nobody: it is over, with why it failed.
        let failed = RefCell::new(BTreeSet::new());
        let untold = RefCell::new(Vec::new());
        let with_boot = RefCell::new(Vec::new());
        let owner_boot = hands::tools::child_registry::owner()["boot"].clone();
        let wakes = Self::unanswered_wake_waits(&arc)?;
        let owed_jobs = heart::asks::owed(&arc)?;
        arc.recover_incomplete_where(0, |t| {
            let Some(why) = &t.last_error else {
                return false;
            };
            if heart::scheduler::is_occurrence(&t.inbound_key) {
                failed.borrow_mut().insert(t.inbound_key.clone());
                return false;
            }
            if !t.payload["sense_id"].is_null() {
                return false;
            }
            let known = waiting::sender_sees_to_it(&t.payload, why);
            // Another machine tells of its own.
            let theirs = elsewhere(t.machine_id.as_deref());
            // The agent, told of this one, might answer it after all.
            if !theirs && earlier_boot(t.payload["boot_id"].as_str()) {
                with_boot.borrow_mut().push(t.inbound_key.clone());
                return false;
            }
            // The scheduler goes on with that job after its question.
            if !theirs && heart::asks::still_goes_on(&t.inbound_key, &owed_jobs) {
                return false;
            }
            // The task that waits to tell of it still does, unless its sender gets through first.
            if wakes && !known && !theirs {
                return false;
            }
            if theirs || owner_stopped(&t.payload["owner"]) {
                failed.borrow_mut().insert(t.inbound_key.clone());
                if !known && !theirs {
                    untold
                        .borrow_mut()
                        .push((t.inbound_key.clone(), why.clone()));
                }
            } else if !known && t.payload["owner"]["boot"] != owner_boot {
                // Looked at again until its process is gone. It holds no session meanwhile.
                left.borrow_mut().insert(t.inbound_key.clone(), Value::Null);
            }
            false
        })?;
        *in_doubt = Some(left.into_inner());
        drop(in_doubt);
        let failed = failed.into_inner();
        let mut untold = untold.into_inner();
        let mut turns = Vec::new();
        let mut lost: Vec<(String, String)> = Vec::new();
        let mut with_boot = with_boot.into_inner();
        for turn in found.replay {
            let command = turn.payload["command"] == true;
            let theirs = elsewhere(turn.machine_id.as_deref());
            if !theirs
                && earlier_boot(turn.payload["boot_id"].as_str())
                && let Ok(req) = serde_json::from_value::<TurnRequest>(turn.payload.clone())
                && !self
                    .has_reply(&arc, &req, &turn.inbound_key)
                    .unwrap_or(false)
            {
                with_boot.push(turn.inbound_key);
                continue;
            }
            // Run here as well, one that failed would be told of, and run again by the scheduler.
            if !theirs && heart::asks::still_goes_on(&turn.inbound_key, &owed_jobs) {
                continue;
            }
            let scheduled = if turn.payload["owner"].is_null() {
                None
            } else {
                heart::scheduler::still_scheduled(&arc, &turn.inbound_key)?
            };
            // Turning a task off means it doesn't wake again. A turn it woke that has done some of
            // its work goes on, except for pause questions: only the scheduler can check that
            // the pause still applies and that the turn still has permission to resume it.
            let scheduled = scheduled.filter(|on| {
                *on || !turn.has_stepped() || heart::habit_pause::is_question(&turn.inbound_key)
            });
            let schedulers =
                scheduled.is_some() && heart::scheduler::is_occurrence(&turn.inbound_key);
            if turn.fruitless() >= MAX_TURN_ATTEMPTS && !theirs {
                let why = format!(
                    "the daemon stopped this turn {MAX_TURN_ATTEMPTS} times in a row before it \
                     finished another step; it won't be tried again"
                );
                if !command && !schedulers {
                    untold.push((turn.inbound_key.clone(), why.clone()));
                }
                lost.push((turn.inbound_key, why));
                continue;
            }
            let why = match (scheduled, serde_json::from_value(turn.payload.clone())) {
                (Some(true), _) => continue,
                (Some(false), _) => {
                    "the daemon stopped while this turn ran, and its habit or task is no longer on"
                }
                _ if theirs => ouro_arc::LEFT_ELSEWHERE,
                (None, Ok(_)) if command => {
                    "the command running this turn was stopped; send the message again if it is \
                     still wanted"
                }
                (None, Ok(req)) => {
                    turns.push(req);
                    continue;
                }
                (None, Err(_)) => {
                    "the daemon stopped while this turn ran, and an older version had saved too \
                     little of it to run it again"
                }
            };
            // The scheduler looks after its own, and so does another machine.
            if !command && !theirs && !schedulers {
                untold.push((turn.inbound_key.clone(), why.into()));
            }
            lost.push((turn.inbound_key, why.into()));
        }
        for key in &with_boot {
            arc.complete_turn_early(key, &ended_with_boot())?;
        }
        // Told first: stopped in between, the next start tells of them again rather than never.
        let settled = self.tell_unanswered(&untold).and_then(|()| {
            // One its caller has sent again meanwhile runs, and has no error any more.
            arc.recover_incomplete_where(0, |t| {
                t.last_error.is_some() && failed.contains(&t.inbound_key)
            })?;
            for (key, why) in &lost {
                arc.fail_turn(key, why, 0)?;
            }
            Ok(())
        });
        self.end_unwanted_commands(&arc);
        if let Err(error) = settled {
            // The next start finds them again. The turns that can go on don't wait for that.
            let now = self.clock.now_ms();
            self.sink.emit(
                TelemetryEvent::new("daemon", "turns_not_settled", Level::Warn, now)
                    .attr("error", error.to_string()),
            );
            return Ok(turns);
        }
        if !lost.is_empty() {
            let keys: Vec<String> = lost.into_iter().map(|(key, _)| key).collect();
            let event = TelemetryEvent::new(
                "daemon",
                "turns_abandoned",
                Level::Warn,
                self.clock.now_ms(),
            );
            EchoSink::stderr(self.telemetry_sink(), Level::Warn).emit(event.attr("turns", keys));
        }
        Ok(turns)
    }

    /// Settles a failed turn that nobody waits for any more: its client has gone, or it went on
    /// after a restart. The agent is told, unless someone stopped the turn. One that failed before
    /// it started is left for the next start.
    pub(crate) fn unheard_turn_failed(&self, req: &TurnRequest, error: &DaemonError) -> Result<()> {
        let Some(key) = &req.inbound_key else {
            return Ok(());
        };
        let (arc, why) = (self.arc_store()?, error.to_string());
        let turn = arc.turn_attempt(key)?;
        if turn.is_none_or(|t| t.last_error.as_ref() != Some(&why)) {
            return Ok(());
        }
        let stopped = matches!(
            error,
            DaemonError::Turn(TurnError::Model(ModelError::Cancelled))
        );
        if !stopped {
            self.tell_unanswered(&[(key.clone(), why)])?;
        }
        arc.recover_incomplete_where(0, |t| t.inbound_key == *key && t.last_error.is_some())?;
        Ok(())
    }

    /// Wakes the agent once about messages that failed and won't run again, each with why, so that
    /// whoever sent one hears from it.
    fn tell_unanswered(&self, turns: &[(String, String)]) -> Result<()> {
        if turns.is_empty() {
            return Ok(());
        }
        let list = self.unanswered_list(&self.arc_store()?, turns)?;
        self.wake_agent("", "Messages were left unanswered".into(), list)?;
        Ok(())
    }

    /// What wakes the agent for `turns`, each a failed message's key and why it failed.
    fn unanswered_list(&self, arc: &ArcStore, turns: &[(String, String)]) -> Result<String> {
        let mut list = Vec::new();
        for (key, why) in turns {
            // The key stays whole: it says which messages the agent was told of.
            let why = self.redactor.redact(why);
            list.push(format!("{}{why}", waiting::listed(key)));
            for with in arc.joined_to(key)? {
                list.push(format!("- `{with}`: it was read together with `{key}`"));
            }
        }
        Ok(format!(
            "These messages failed and won't run again by themselves:\n{}\n\nEach is in \
             `inbound_journal` under its key: read it with `arc_query`. A turn may have acted \
             before it failed, so check before you repeat anything. Answer what still matters, \
             leave what was replaced or is out of date, and tell a sender who still waits if \
             you won't do what they asked.",
            list.join("\n")
        ))
    }

    /// Has every turn leave at the end of the step it is in, for the daemon that replaces this one
    /// to go on with, and starts no other. It can't be taken back. Sub-agents leave in the same
    /// way. Approved calls run on, since nothing could go on with those.
    pub(crate) fn let_turns_go(&self) {
        self.leaving.cancel();
        if let Ok(arc) = self.arc_store() {
            ChildRegistry::for_store(&arc).let_go();
        }
    }

    /// Has the foreground commands of turns run apart from this process, started by `program`, so
    /// that they go on when this process ends. The next daemon waits for them.
    pub fn start_commands_with(&self, program: PathBuf) {
        let _ = self.commands_apart.program.set(program);
    }

    /// Has this process leave its commands to the one that replaces it, though it is asked to stop.
    pub(crate) fn is_replaced(&self) {
        self.commands_apart.replaced.cancel();
    }

    /// How many turns only wait for a command that goes on without this process.
    pub(crate) fn turns_waiting_apart(&self) -> usize {
        self.commands_apart.asks.waiting()
    }

    /// Ends the commands of turns that run apart from this process, which stops for good. None
    /// starts after that, and no turn goes on with what came of one. One that is replaced leaves
    /// them to the next process.
    pub fn end_commands(&self) {
        if self.commands_apart.replaced.is_cancelled() {
            return;
        }
        let dir = self.bundle().root().join(APART);
        self.commands_apart.asks.end_all(&dir);
    }

    /// How many turns this process runs or hasn't settled yet, the sense host's among them.
    pub(crate) fn turns_unsettled(&self, sense_host: Option<&Host>) -> usize {
        let chats = sense_host.map_or(0, |host| host.active_turns_snapshot().len());
        self.unsettled.load(Ordering::SeqCst) + chats
    }

    /// Whether [`Self::interrupted_turns`] left turns whose process may still live.
    pub(crate) fn has_turns_in_doubt(&self) -> bool {
        #[cfg(windows)]
        if !self.foreground_exits.sessions().is_empty() {
            return true;
        }
        let in_doubt = self.in_doubt.lock().unwrap_or_else(PoisonError::into_inner);
        in_doubt.as_ref().is_some_and(|turns| !turns.is_empty())
    }

    pub fn migrate_arc(&self) -> Result<ImportReceipt> {
        let arc = self.arc_store()?;
        let receipt = import_v1_arc(self.bundle().root(), &arc)?;
        self.mark_snapshots_dirty();
        Ok(receipt)
    }

    pub fn search(&self, query: &str) -> Value {
        let mut tools =
            DaemonTools::new(self.bundle().root().to_path_buf(), Arc::clone(&self.clock))
                .with_redactor(Arc::clone(&self.redactor));
        if let Ok(Some(arc)) = self.open_arc_readonly() {
            tools = tools.with_store(Arc::new(arc));
        }
        tools.search(query)
    }

    /// Every promise, for an agent's session to read: the keys in its links are hidden.
    pub fn obligations_snapshot(&self) -> Result<Value> {
        Ok(recent_exchange::records_elsewhere(&self.promises_whole()?))
    }

    /// Every promise with its links whole and secrets redacted, for the companion apps a person reads.
    pub(crate) fn promises_whole(&self) -> Result<Value> {
        let Some(arc) = self.open_arc_readonly()? else {
            return Ok(json!({"outward": [], "inner": [], "total": 0}));
        };
        let map_rec = |lane: &str, r: ouro_arc::Record| {
            let title = r
                .body
                .get("title")
                .or_else(|| r.body.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or(&r.id)
                .to_string();
            let status = r
                .body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("open")
                .to_string();
            let due_at = r
                .body
                .get("dueAt")
                .or_else(|| r.body.get("due_at"))
                .and_then(Value::as_str)
                .map(str::to_string);
            json!({
                "id": r.id,
                "title": title,
                "status": status,
                "dueAt": due_at,
                "lane": lane,
                "generation": r.generation,
                "body": r.body,
            })
        };
        let outward: Vec<Value> = arc
            .list(KIND_OBLIGATIONS)?
            .into_iter()
            .map(|r| map_rec("outward", r))
            .collect();
        let inner: Vec<Value> = arc
            .list(KIND_OBLIGATIONS_INNER)?
            .into_iter()
            .map(|r| map_rec("inner", r))
            .collect();
        let total = outward.len() + inner.len();
        let promises = json!({"outward": outward, "inner": inner, "total": total});
        Ok(self.redactor.redact_value(&promises))
    }

    /// What the agent cares about, as it wrote it in `cares.md`, for the companions: `{"text"}`
    /// without the settings at the top (empty when it has written nothing), or `{"error"}` when
    /// the page is there but can't be read.
    pub(crate) fn cares_page(&self) -> Value {
        match std::fs::read_to_string(self.bundle().root().join("cares.md")) {
            Ok(page) => {
                let text =
                    ouro_mind::bundle::split_frontmatter(&page).map_or(page, |(_, body)| body);
                json!({"text": self.redactor.redact(text.trim())})
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"text": ""}),
            Err(e) => json!({"error": e.to_string()}),
        }
    }

    pub fn approvals_snapshot(&self) -> Result<Value> {
        let Some(arc) = self.open_arc_readonly()? else {
            return Ok(json!({"approvals": []}));
        };
        let now = self.clock.now_ms();
        let items: Vec<Value> = arc
            .list_approvals(Some(now))?
            .into_iter()
            .map(|c| {
                let title = format!("Approve `{}`", c.tool_call.name);
                let summary = format!(
                    "Session `{}` requested `{}` ({})",
                    c.session_id,
                    c.tool_call.name,
                    self.redactor.redact_json(&c.tool_call.input)
                );
                json!({
                    "id": c.id,
                    "title": title,
                    "summary": self.redactor.redact(&summary),
                    "checkpoint_id": c.id,
                    "session_id": c.session_id,
                    "tool": c.tool_call.name,
                    "arguments": c.tool_call.input,
                    "digest": c.digest,
                    "expires_at_ms": c.expires_at_ms,
                    "min_approver_trust": c.min_approver_trust,
                })
            })
            .collect();
        Ok(json!({"approvals": items}))
    }

    pub fn senses_snapshot(&self, sense_host: Option<&Host>) -> Value {
        let attached = if sense_host.is_none() {
            self.sense_host()
        } else {
            None
        };
        sense_bridge::senses_snapshot(self, sense_host.or(attached.as_ref()))
    }

    /// One conversation's messages, as the people in it said them (without the evidence the
    /// harness put in front of each user turn).
    pub fn read_conversation(&self, session: &str) -> Result<Value> {
        let canonical = self.canonical_session(session);
        let session: &str = &canonical;
        let history = self.inspect_conversation(session)?;
        let messages: Vec<Value> = history
            .iter()
            .map(|m| {
                json!({
                    "role": format!("{:?}", m.role).to_lowercase(),
                    "text": self.redactor.redact(&spoken_text(m)),
                    "blocks": m.content.len(),
                })
            })
            .collect();
        Ok(json!({
            "id": session,
            "message_count": messages.len(),
            "messages": messages,
        }))
    }

    pub fn composed_ui_view(
        &self,
        view: &str,
        sense_host: Option<&Host>,
    ) -> std::result::Result<Value, String> {
        let _budget = ouro_arc::ReadBudget::enter(ouro_arc::DAEMON_STATUS_READ_LIMIT, || false);
        let status = self
            .status_with_host(sense_host)
            .map_err(|e| e.to_string())?;
        self.composed_ui_view_of(view, sense_host, status)
    }

    fn composed_ui_view_of(
        &self,
        view: &str,
        sense_host: Option<&Host>,
        status: Value,
    ) -> std::result::Result<Value, String> {
        if !status["state"]["read_error"].is_null() {
            if !matches!(view, "status" | "overview") {
                return Err(status["message"]
                    .as_str()
                    .unwrap_or("Status was partly read.")
                    .into());
            }
            return build_view(
                view,
                &ViewSnapshot {
                    agent: self.bundle().agent.name.clone(),
                    status,
                    conversations: Value::Null,
                    obligations: Value::Null,
                    senses: Value::Null,
                    approvals: Value::Null,
                    doctor: Value::Null,
                },
            );
        }
        let mut part = "composed_ui.conversations";
        let snap = (|| -> Result<ViewSnapshot> {
            let conversations = self.list_conversations()?;
            part = "composed_ui.obligations";
            let obligations = self.obligations_snapshot()?;
            part = "composed_ui.senses";
            let senses = self.senses_snapshot(sense_host);
            if let Some(stopped) = ouro_arc::ReadBudget::stopped() {
                return Err(stopped.into());
            }
            part = "composed_ui.approvals";
            let approvals = self.approvals_snapshot()?;
            part = "composed_ui.doctor";
            let doctor = self.doctor_with_status(Some(&status));
            // The doctor may have recorded a genuine error before a later read stopped.
            if let Some(error) = doctor["read_error"].as_str() {
                return Err(DaemonError::ControlApi(error.into()));
            }
            if let Some(stopped) = ouro_arc::ReadBudget::stopped() {
                return Err(stopped.into());
            }
            Ok(ViewSnapshot {
                agent: self.bundle().agent.name.clone(),
                status: status.clone(),
                conversations,
                obligations,
                senses,
                approvals,
                doctor,
            })
        })();
        match snap {
            Ok(snap) => build_view(view, &snap),
            Err(error) => {
                let mut partial = status;
                if !matches!(
                    error,
                    DaemonError::Arc(ouro_arc::ArcError::ReadStopped { .. })
                ) {
                    partial["error"] = json!(error.to_string());
                }
                partial["status"] = json!("partial");
                partial["ready"] = json!(false);
                partial["state"]["read_error"] = json!(error.to_string());
                partial["state"]["unread"] = json!([part]);
                partial["message"] = json!(format!(
                    "Agent `{}` was only partly read: {error}. Not read: {part}.",
                    self.bundle().agent.name
                ));
                self.composed_ui_view_of(view, sense_host, partial)
            }
        }
    }

    /// Executes a declared Ouro Action on the daemon, returning a typed `outcome/1` +
    /// `structuredContent.ouro` Composed UI tree. Supports both canonical `ouro-v2.actions.mts`
    /// snake_case action IDs and CLI kebab-case aliases.
    pub fn execute_action(
        &self,
        action: &str,
        input: &Value,
        sense_host: Option<&Host>,
        model: &dyn ModelExecutor,
        default_lane: LaneName,
    ) -> Result<Value> {
        self.execute_action_inner(
            action,
            input,
            sense_host,
            model,
            None,
            None,
            default_lane,
            |answer, session| self.decide_approval(answer, session, default_lane, model),
        )
    }

    /// Executes an action with `model` as the executor for `default_lane`; an action on the
    /// other lane (`delegate` with `lane`) runs on that lane's own executor.
    pub fn execute_action_arc(
        &self,
        action: &str,
        input: &Value,
        sense_host: Option<&Host>,
        model: Arc<dyn ModelExecutor>,
        default_lane: LaneName,
    ) -> Result<Value> {
        let lanes = self.lane_executors_for(default_lane, model);
        self.execute_action_with_lanes(action, input, sense_host, &lanes, default_lane)
    }

    /// Executes an action, running each model call on the executor for its own lane.
    pub fn execute_action_with_lanes(
        &self,
        action: &str,
        input: &Value,
        sense_host: Option<&Host>,
        lanes: &LaneExecutorRegistry,
        default_lane: LaneName,
    ) -> Result<Value> {
        self.execute_action_with_decider(
            action,
            input,
            sense_host,
            lanes,
            default_lane,
            |answer, session| {
                self.decide_approval_arc(
                    answer,
                    session,
                    default_lane,
                    lanes.executor(default_lane),
                )
            },
        )
    }

    fn execute_action_with_decider(
        &self,
        action: &str,
        input: &Value,
        sense_host: Option<&Host>,
        lanes: &LaneExecutorRegistry,
        default_lane: LaneName,
        decide: impl FnOnce(&ApprovalAnswer, Option<&str>) -> Result<TurnReport>,
    ) -> Result<Value> {
        let model = lanes.executor(default_lane);
        self.execute_action_inner(
            action,
            input,
            sense_host,
            model.as_ref(),
            Some(Arc::clone(&model)),
            Some(lanes),
            default_lane,
            decide,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_action_inner(
        &self,
        action: &str,
        input: &Value,
        sense_host: Option<&Host>,
        model: &dyn ModelExecutor,
        model_arc: Option<Arc<dyn ModelExecutor>>,
        lanes: Option<&LaneExecutorRegistry>,
        default_lane: LaneName,
        decide: impl FnOnce(&ApprovalAnswer, Option<&str>) -> Result<TurnReport>,
    ) -> Result<Value> {
        let agent = self.bundle().agent.name.clone();
        match action {
            "sent_message_status" => {
                let session_id = input["conversationId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "Name the chat that sent the message in `conversationId`.".into(),
                        )
                    })?;
                let ctx = ToolContext {
                    bundle_id: agent,
                    session_id: session_id.into(),
                    trust: Trust::Own,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                    room_bytes: None,
                };
                let tools =
                    DaemonTools::new(self.bundle().root().to_path_buf(), Arc::clone(&self.clock))
                        .with_store(Arc::new(self.arc_store()?))
                        .with_sense_host(Arc::clone(&self.sense_host))
                        .with_copies(Arc::clone(&self.copies));
                let status = tools.sent_message_status(
                    &json!({"message_id": input["messageId"]}),
                    &ctx,
                    &CancelToken::new(),
                )?;
                Ok(json!({
                    "messageId": status["message_id"],
                    "submission": status["submission"],
                    "state": status["state"],
                    "attempts": status["attempts"],
                    "elapsedSinceReceivedMs": status["elapsed_since_received_ms"],
                    "note": status["note"],
                }))
            }
            "pause" | "resume" => {
                let paused = action == "pause";
                if let Some(requested) = input.get("requested_at_ms") {
                    let requested = requested.as_u64().ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "`requested_at_ms` must be a non-negative integer".into(),
                        )
                    })?;
                    // Never let a client's clock put the flag in the future.
                    if !self.arc_store()?.set_flag_if_newer(
                        PAUSE_CONTROL_FLAG,
                        paused,
                        requested.min(self.clock.now_ms()),
                    )? {
                        return Err(superseded(action));
                    }
                } else {
                    self.set_paused(paused)?;
                }
                // A later choice saved beside the database meanwhile still stands.
                if self.is_paused() != paused {
                    return Err(superseded(action));
                }
                if let Some(h) = sense_host.cloned().or_else(|| self.sense_host()) {
                    h.notify_pause(paused);
                }
                let view = self.composed_ui_view("senses", sense_host).ok();
                Ok(json!({
                    "ok": true,
                    "action": action,
                    "paused": paused,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": action,
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "agent", "id": agent},
                        "state": "done",
                        "summary": if paused { "Paused outbound notices without calling a model." } else { "Resumed outbound notices." },
                        "postcondition": {"checked": true, "holds": self.is_paused() == paused, "how": "read control_flags.paused in state/ouro.db"},
                        "receipt": null,
                        "next": [{"command": "ouro-v2 senses --json", "why": "check sense and pause status"}],
                    },
                    "structuredContent": view.and_then(|v| v.get("structuredContent").cloned()),
                }))
            }
            "set_sense_paused" => {
                let sense_id = input
                    .get("senseId")
                    .or_else(|| input.get("sense_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("*");
                let Some(paused) = input.get("paused").and_then(Value::as_bool) else {
                    return Err(DaemonError::InvalidActionInput(
                        "`paused` (boolean) is required".into(),
                    ));
                };
                self.set_sense_paused(sense_id, paused)?;
                if let Some(h) = sense_host.cloned().or_else(|| self.sense_host()) {
                    if matches!(sense_id.trim(), "" | "*") {
                        h.notify_pause(self.is_paused());
                    } else {
                        h.notify_sense_pause(sense_id);
                    }
                }
                let view = self.composed_ui_view("senses", sense_host).ok();
                Ok(json!({
                    "ok": true,
                    "action": "set_sense_paused",
                    "senseId": sense_id,
                    "paused": paused,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "set_sense_paused",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "sense", "id": sense_id},
                        "state": "done",
                        "summary": if paused { format!("Paused sense `{sense_id}`.") } else { format!("Resumed sense `{sense_id}`.") },
                        "postcondition": {"checked": true, "holds": true, "how": "updated sense pause flag in state/ouro.db"},
                        "receipt": null,
                        "next": [{"command": "ouro-v2 senses --json", "why": "check sense status"}],
                    },
                    "structuredContent": view.and_then(|v| v.get("structuredContent").cloned()),
                }))
            }
            "migrate-arc" | "migrate_bundle" => {
                if action == "migrate_bundle"
                    && input
                        .get("destination")
                        .and_then(Value::as_str)
                        .is_none_or(|d| d.trim().is_empty())
                {
                    return Err(DaemonError::InvalidActionInput(
                        "`destination` (non-empty string) is required".into(),
                    ));
                }
                let receipt = self.migrate_arc()?;
                let inserted: u64 = receipt.inserted.values().sum();
                let export = self
                    .export_snapshots(ExportOptions {
                        prune_stale: false,
                        require_state_ignored: false,
                    })
                    .ok();
                let result_text = format!(
                    "Imported {inserted} new record(s); {} quarantined.",
                    receipt.quarantined.len()
                );
                Ok(json!({
                    "ok": true,
                    "action": action,
                    "result": result_text,
                    "data": {
                        "importer_version": receipt.importer_version,
                        "counts": receipt.counts,
                        "inserted": receipt.inserted,
                        "quarantined": receipt.quarantined,
                        "exported": export.map(|e| e.written.len()),
                    },
                    "outcome": {
                        "ax": "outcome/1",
                        "action": action,
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "bundle", "id": agent},
                        "state": "done",
                        "summary": result_text,
                        "postcondition": {"checked": true, "holds": true, "how": "committed SQLite WAL transaction"},
                        "receipt": null,
                        "next": [{"command": "ouro-v2 status --json", "why": "inspect imported arc record counts"}],
                    },
                }))
            }
            "export-snapshots" => {
                let prune_stale = input
                    .get("prune_stale")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let require_state_ignored = input
                    .get("require_state_ignored")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let receipt = self.export_snapshots(ExportOptions {
                    prune_stale,
                    require_state_ignored,
                })?;
                Ok(json!({
                    "ok": true,
                    "action": "export-snapshots",
                    "data": {
                        "written": receipt.written,
                        "unchanged": receipt.unchanged,
                        "removed": receipt.removed,
                        "skipped_modified": receipt.skipped_modified,
                    },
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "export-snapshots",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "bundle", "id": agent},
                        "state": "done",
                        "summary": format!("Exported {} file(s), pruned {} stale file(s).", receipt.written.len(), receipt.removed.len()),
                        "postcondition": {"checked": true, "holds": true, "how": "wrote deterministic arc snapshots atomically"},
                        "receipt": null,
                        "next": [{"command": "ouro-v2 status --json", "why": "verify bundle state"}],
                    },
                }))
            }
            "doctor" => {
                let data = self.doctor();
                let ok = data["ok"].as_bool().unwrap_or(false);
                let view = self.composed_ui_view("doctor", sense_host).ok();
                Ok(json!({
                    "ok": true,
                    "action": "doctor",
                    "data": data,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "doctor",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "bundle", "id": agent},
                        "state": "done",
                        "summary": if ok { "All doctor checks passed." } else { "Doctor found bundle issues." },
                        "postcondition": {"checked": true, "holds": true, "how": "evaluated bundle, lanes, plugins, and sandbox"},
                        "receipt": null,
                        "next": [{"command": "ouro-v2 bundle inspect --json", "why": "inspect bundle lanes and files"}],
                    },
                    "structuredContent": view.and_then(|v| v.get("structuredContent").cloned()),
                }))
            }
            "status" | "get_status" => {
                let _budget =
                    ouro_arc::ReadBudget::enter(ouro_arc::DAEMON_STATUS_READ_LIMIT, || false);
                let measured = self.status_with_host(sense_host)?;
                let view = self
                    .composed_ui_view_of("status", sense_host, measured)
                    .map_err(DaemonError::ControlApi)?;
                let data = view
                    .pointer("/structuredContent/ouro/data")
                    .cloned()
                    .ok_or_else(|| {
                        DaemonError::ControlApi("composed status has no observation".into())
                    })?;
                let whole = data["state"]["read_error"].is_null();
                Ok(json!({
                    "ok": whole,
                    "action": action,
                    "status": data["status"],
                    "data": data,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": action,
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "agent", "id": agent},
                        "state": if whole { "done" } else { "uncertain" },
                        "summary": if whole { json!(format!("Agent {agent} status retrieved.")) } else { data["message"].clone() },
                        "postcondition": {"checked": true, "holds": whole, "how": "read live bundle and arc state"},
                        "receipt": null,
                        "next": [],
                    },
                    "structuredContent": view.get("structuredContent").cloned(),
                }))
            }
            "inspect_obligations" => {
                let data = self.obligations_snapshot()?;
                let count = data["total"].as_u64().unwrap_or(0);
                let view = self.composed_ui_view("obligations", sense_host).ok();
                Ok(json!({
                    "ok": true,
                    "action": "inspect_obligations",
                    "count": count,
                    "data": data,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "inspect_obligations",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "agent", "id": agent},
                        "state": "done",
                        "summary": format!("Found {count} tracked obligation(s)."),
                        "postcondition": {"checked": true, "holds": true, "how": "read obligations from state/ouro.db"},
                        "receipt": null,
                        "next": [],
                    },
                    "structuredContent": view.and_then(|v| v.get("structuredContent").cloned()),
                }))
            }
            "send-message" | "send_message" | "run-turn" => {
                let message = input
                    .get("message")
                    .or_else(|| input.get("text"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "`message` or `text` (non-empty string) is required".into(),
                        )
                    })?;
                let session = input
                    .get("session")
                    .or_else(|| input.get("conversationId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("companion");
                let mut req = TurnRequest::new(session, message);
                req.lane = default_lane;
                req.trust = Trust::Own;
                let r = match model_arc {
                    Some(m) => self.run_turn_arc(&req, m)?,
                    None => self.run_turn(&req, model)?,
                };
                Ok(json!({
                    "ok": true,
                    "action": action,
                    "messageId": r.inbound_key,
                    "data": r.to_json(),
                    "outcome": {
                        "ax": "outcome/1",
                        "action": action,
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "conversation", "id": session},
                        "state": if r.status == "refused" { "refused" } else if r.approval.is_some() { "needs-human" } else { "done" },
                        "summary": if r.approval.is_some() { "Turn paused awaiting digest-bound approval.".into() } else { format!("Turn {}: {}", r.status, r.text) },
                        "postcondition": {"checked": true, "holds": r.approval.is_none() && r.status != "refused", "how": "saved conversation history"},
                        "receipt": null,
                        "next": [],
                    },
                }))
            }
            "decide-approval" | "decide_checkpoint" => {
                let checkpoint_id = input
                    .get("checkpoint_id")
                    .or_else(|| input.get("approvalId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "`checkpoint_id` or `approvalId` is required".into(),
                        )
                    })?;
                let digest = input.get("digest").and_then(Value::as_str).ok_or_else(|| {
                    DaemonError::InvalidActionInput("`digest` is required".into())
                })?;
                let approved = match input.get("approved").and_then(Value::as_bool) {
                    Some(b) => b,
                    None => match input.get("decision").and_then(Value::as_str) {
                        Some("approve") => true,
                        Some("deny") => false,
                        _ => {
                            return Err(DaemonError::InvalidActionInput(
                                "`approved` (bool) or `decision` (`approve`|`deny`) is required"
                                    .into(),
                            ));
                        }
                    },
                };
                let answer = ApprovalAnswer {
                    checkpoint_id: checkpoint_id.into(),
                    digest: digest.into(),
                    approved,
                    actor_trust: Trust::Family,
                };
                let r = decide(&answer, input.get("session").and_then(Value::as_str))?;
                let view = self.composed_ui_view("approvals", sense_host).ok();
                Ok(json!({
                    "ok": true,
                    "action": action,
                    "decision": if approved { "approve" } else { "deny" },
                    "data": r.to_json(),
                    "outcome": {
                        "ax": "outcome/1",
                        "action": action,
                        "effect": "others",
                        "audience": {"only": false, "who": "the agent and the approved tool's target"},
                        "target": {"kind": "approval", "id": checkpoint_id},
                        "state": "done",
                        "summary": if approved { format!("Approved checkpoint {checkpoint_id}.") } else { format!("Denied checkpoint {checkpoint_id}.") },
                        "postcondition": {"checked": true, "holds": true, "how": "verified digest and consumed single-use checkpoint"},
                        "receipt": {
                            "id": checkpoint_id,
                            "at": self.clock.now_ms().to_string(),
                            "by": "operator",
                            "why": if approved { "approved via control API" } else { "denied via control API" },
                        },
                        "next": [{"command": "ouro-v2 approvals --json", "why": "check remaining approvals"}],
                    },
                    "structuredContent": view.and_then(|v| v.get("structuredContent").cloned()),
                }))
            }
            "delegate" => {
                let task = input
                    .get("task")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "`task` (non-empty string) is required".into(),
                        )
                    })?;
                let session = input
                    .get("session")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("mcp");
                let lane = match input.get("lane").and_then(Value::as_str) {
                    Some("inner") => LaneName::Inner,
                    Some("outward") => LaneName::Outward,
                    None | Some("") => default_lane,
                    Some(other) => {
                        return Err(DaemonError::InvalidActionInput(format!(
                            "unknown lane `{other}`; use outward or inner"
                        )));
                    }
                };
                let trust = match input.get("trust").and_then(Value::as_str) {
                    None | Some("") => Trust::Own,
                    Some(name) => Trust::parse(name).ok_or_else(|| {
                        DaemonError::InvalidActionInput(format!("unknown trust `{name}`"))
                    })?,
                };
                let m = match lanes {
                    Some(lanes) => lanes.executor(lane),
                    None => model_arc.ok_or_else(|| {
                        DaemonError::ControlApi(
                            "delegate action requires shared model executor".into(),
                        )
                    })?,
                };
                let data = self.delegate_subagent(session, task, lane, trust, m)?;
                let status = data["result"]["status"].as_str().unwrap_or("failed");
                let completed = status == "completed";
                let why = data["result"]["summary"].as_str().unwrap_or_default();
                let why = why.lines().next().filter(|l| !l.trim().is_empty());
                Ok(json!({
                    "ok": completed,
                    "action": "delegate",
                    "data": data,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "delegate",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "agent", "id": agent},
                        "state": if completed { "done" } else { "failed" },
                        "summary": format!("Delegated sub-agent task {}.", status.replace('_', " ")),
                        "error": (!completed).then(|| json!({"code": status, "message": why.unwrap_or(status)})),
                        "postcondition": {"checked": true, "holds": completed, "how": "ran isolated sub-agent and persisted record in arc"},
                        "receipt": null,
                        "next": [],
                    },
                }))
            }
            "search" => {
                let query = input
                    .get("query")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        DaemonError::InvalidActionInput(
                            "`query` (non-empty string) is required".into(),
                        )
                    })?;
                let data = self.search(query);
                let count = data["matches"].as_array().map_or(0, Vec::len);
                Ok(json!({
                    "ok": true,
                    "action": "search",
                    "data": data,
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "search",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "agent", "id": agent},
                        "state": "done",
                        "summary": format!("Found {count} memory match(es)."),
                        "postcondition": {"checked": true, "holds": true, "how": "searched desk diary, notes, and arc records"},
                        "receipt": null,
                        "next": [],
                    },
                }))
            }
            "job-kill" => {
                let job_id = input.get("job_id").and_then(Value::as_str).ok_or_else(|| {
                    DaemonError::InvalidActionInput("`job_id` is required".into())
                })?;
                let jobs = self.job_manager()?;
                let job = jobs
                    .kill(job_id)
                    .map_err(|e| DaemonError::InvalidActionInput(e.to_string()))?;
                Ok(json!({
                    "ok": true,
                    "action": "job-kill",
                    "data": jobs.describe(&job, 2000),
                    "outcome": {
                        "ax": "outcome/1",
                        "action": "job-kill",
                        "effect": "private",
                        "audience": {"only": true, "who": "only you"},
                        "target": {"kind": "job", "id": job_id},
                        "state": "done",
                        "summary": format!("Job {job_id} is {}.", job.status.as_str()),
                        "postcondition": {"checked": true, "holds": job.status != ouro_arc::JobStatus::Running, "how": "process group terminated and status recorded in arc"},
                        "receipt": null,
                        "next": [],
                    },
                }))
            }
            other => Err(DaemonError::UnknownAction(other.into())),
        }
    }

    /// Spawns and runs an isolated in-process sub-agent through [`DaemonSubagentSpawner`].
    pub fn delegate_subagent(
        &self,
        parent_session: &str,
        task: &str,
        lane: LaneName,
        trust: Trust,
        model: Arc<dyn ModelExecutor>,
    ) -> Result<Value> {
        self.delegate_scoped(parent_session, task, lane, trust, model, None)
    }

    /// Goes on with the sub-agents a stopped daemon left in the middle, each from its last saved
    /// step and under its own id, also when the turn that started it is over. One that can't go on
    /// is over, and its parent is told what it did.
    pub(crate) fn resume_subagents(&self) -> Result<()> {
        let shared = self.ensure_state()?;
        let children = ChildRegistry::for_store(&shared.arc);
        let most = u64::from(MAX_TURN_ATTEMPTS);
        let now = self.clock.now_ms();
        let over = |id: &str, why: &str| {
            self.log_sink().emit(
                TelemetryEvent::new("subagents", "subagent_not_resumed", Level::Warn, now)
                    .attr("subagent_id", id)
                    .attr("error", why),
            );
        };
        for left in children.take_over(most, now, over) {
            let id = left.id.clone();
            if let Err(error) = self.resume_subagent(shared, left) {
                over(&id, &error.to_string());
                children.finish(&id, children.cannot_go_on(&id), self.clock.now_ms());
            }
        }
        Ok(())
    }

    fn resume_subagent(&self, shared: &Arc<SharedState>, mut left: Left) -> Result<()> {
        // What is wrong with them would quote them, and this goes to the log.
        let steps: Steps = serde_json::from_value(left.steps.take()).map_err(|_| {
            DaemonError::ControlApi("this version can't read its saved steps".into())
        })?;
        let mut req = TurnRequest::new(&left.session, &steps.spec.task);
        let mut lanes = [LaneName::Outward, LaneName::Inner].into_iter();
        let lane = lanes.find(|lane| lane.as_str() == steps.lane);
        req.lane = lane.ok_or_else(|| DaemonError::LaneIncomplete(steps.lane.clone()))?;
        let (model_name, pinned) = self.pin_lane(req.lane)?;
        let model = match pinned {
            Some(model) => model,
            None => {
                let lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
                let lanes = lanes.as_ref();
                let lanes = lanes.ok_or_else(|| DaemonError::LaneIncomplete(steps.lane.clone()))?;
                lanes.executor(req.lane)
            }
        };
        let model = self.child_waits(Some(model), &model_name, req.lane);
        let hooks = Arc::new(self.hooks()?);
        let base = self.lane_turn_config(&req, &model_name);
        let (asked, cancel) = (steps.asked.clone(), left.cancel.clone());
        req.friend_id.clone_from(&asked.friend);
        // Steps it saved hold their own clock. One with none, and those it starts, were last given a
        // time nobody knows, or none, so they get it at once.
        let clock = self.turn_clock(&req, 0);
        let own = (base.clone(), clock.clone(), None);
        let session = left.session.as_str();
        let tools = self.tools_with_subagents(asked, shared, &hooks, own, None, (&cancel, None));
        let stops = self.stops();
        heart::hand_off::sub_agent_stands_still_when_told(&shared.arc, session, &cancel, stops);
        if let Some(model) = model {
            let whose = (steps.asked.clone(), Some(&cancel));
            let spawner = self.spawner(shared, hooks, (base, clock), model, tools, whose);
            spawner.go_on(left, steps);
        }
        Ok(())
    }

    /// Whether sub-agents a daemon left may still go on, once it is gone for certain.
    pub(crate) fn has_subagents_left(&self) -> bool {
        let arc = self.arc_store();
        arc.is_ok_and(|arc| ChildRegistry::for_store(&arc).any_left())
    }

    fn delegate_scoped(
        &self,
        parent_session: &str,
        task: &str,
        lane: LaneName,
        trust: Trust,
        model: Arc<dyn ModelExecutor>,
        read_only: Option<&[&str]>,
    ) -> Result<Value> {
        let (model_name, pinned) = self.pin_turn(lane, model.as_ref())?;
        let model = pinned.unwrap_or(model);
        let shared = self.ensure_state()?;
        let hooks = Arc::new(self.hooks()?);
        let mut req = TurnRequest::new(parent_session, task);
        req.lane = lane;
        req.trust = trust;
        req.transport = Some("subagent".into());
        // A sub-agent works on its parent's task; the parent's turn carries the board.
        let turn_clock = self.turn_clock(&req, self.clock.now_ms());
        let evidence = self.turn_evidence_at(&req, turn_clock.shown_ms, &mut Default::default());
        let turn = self.lane_turn_config(&req, &model_name);
        let cfg = self.subagent_turn_config(&req, &turn, &evidence);
        let allowed_tools: Vec<String> = shared
            .base_tools
            .descriptors()
            .into_iter()
            .filter(|d| d.name != "shell" || trust >= Trust::Friend)
            .filter(|d| {
                read_only.is_none_or(|names| {
                    d.effect == ouro_core::Effect::Read && names.contains(&d.name.as_str())
                })
            })
            .map(|d| d.name)
            .collect();
        let asked = AskedBy::default();
        let tools = self.live_tools(shared);
        let whose = (asked, None);
        let spawner = self.spawner(shared, hooks, (cfg, turn_clock), model, tools, whose);
        let parent_ctx = ToolContext {
            bundle_id: self.bundle().agent.name.clone(),
            session_id: parent_session.into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let spec = SubagentSpec {
            task: task.into(),
            context_slice: Vec::new(),
            allowed_tools,
            max_steps: None,
            max_tokens: None,
            timeout_ms: None,
            sandbox_profile: "inherit".into(),
        };
        let handle = ouro_core::SubagentSpawner::spawn(&spawner, spec, &parent_ctx)
            .map_err(|e| DaemonError::ControlApi(e.to_string()))?;
        let result = loop {
            let slice = std::time::Duration::from_secs(1);
            match ouro_core::SubagentSpawner::wait_timeout(&spawner, &handle, slice) {
                SubagentState::Finished(result) => break Some(result),
                SubagentState::Unknown => break None,
                SubagentState::Running if self.leaving.is_cancelled() => {
                    let id = &handle.id;
                    return Err(DaemonError::ControlApi(format!(
                        "the daemon is about to restart; sub-agent {id} goes on after that"
                    )));
                }
                SubagentState::Running => {}
            }
        };
        Ok(json!({
            "id": handle.id,
            "result": result,
        }))
    }

    /// The lock that serializes everything touching `session`'s history, held under the
    /// session's canonical id ([`Daemon::canonical_session`]).
    pub fn session_lock(&self, session: &str) -> Arc<Mutex<()>> {
        lock_for_session(&self.session_locks, &self.canonical_session(session))
    }

    /// Takes `lock` if it is free and still `session`'s, or gives it a moment. A turn left behind
    /// holds its lock for good ([`Self::leave_turn_behind`]), so nothing may block on one.
    fn take_session<'l>(&self, lock: &'l Mutex<()>, session: &str) -> Option<MutexGuard<'l, ()>> {
        let taken = match lock.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if taken.is_none() {
            // 20 ms: this lane 12-28, ouroboros#3801, too short to notice in a chat; a guess.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        taken.filter(|_| std::ptr::eq(lock, Arc::as_ptr(&self.session_lock(session))))
    }

    /// The canonical id of `session`. Listings once gave a hashed stand-in's file name as the
    /// id (`teams_x-1a2b3c4d` for `teams:x`). That name opens the same history, so it resolves
    /// here to the id its turns lock, record approvals and drain sends under.
    pub fn canonical_session<'s>(&self, session: &'s str) -> Cow<'s, str> {
        canonical_session(self.bundle().root(), session)
    }

    /// `req` with its session under its canonical id.
    fn canonical_request<'r>(&self, req: &'r TurnRequest) -> Cow<'r, TurnRequest> {
        match self.canonical_session(&req.session) {
            Cow::Borrowed(_) => Cow::Borrowed(req),
            Cow::Owned(session) => Cow::Owned(TurnRequest {
                session,
                ..req.clone()
            }),
        }
    }

    /// What this thread reports until the scope is dropped is of a new turn of `req`'s chat.
    fn begin_turn(&self, req: &TurnRequest) -> TurnScope {
        if req.friend_id.is_none() && req.group.is_none() {
            let session = self.canonical_session(&req.session);
            self.steering.note_nobody_named(&session);
        }
        self.enter_turn(req)
    }

    /// [`Self::begin_turn`] for one that goes on from an approval, which says nothing of who reads.
    fn enter_turn(&self, req: &TurnRequest) -> TurnScope {
        let session = self.canonical_session(&req.session);
        Turn::enter(Some(Turn::new(&session, self.clock.now_ms())))
    }

    /// Sends proactive messages that are recorded in the conversations they go to, naming how
    /// they went out with `via` (see [`outbound_record`]).
    pub fn outbound_recorder(&self, via: &str) -> OutboundRecorder {
        let recorder = OutboundRecorder::new(
            self.bundle().root(),
            Arc::clone(&self.session_locks),
            Arc::clone(&self.clock),
            via,
        );
        match self.ensure_state() {
            Ok(shared) => recorder.with_store(Arc::clone(&shared.arc)),
            Err(error) => recorder.with_store_error(error.to_string()),
        }
    }

    /// Shuts a turn that died out of `session`: nothing it may still save lands, and the next
    /// turn doesn't wait for the lock it holds.
    pub(crate) fn leave_turn_behind(&self, session: &str) {
        let session = self.canonical_session(session);
        // Saves only what is there: every save by the old turn expects the generation before it.
        // It loses to a step the old turn saves meanwhile, which then counts as its last.
        let shut_out = || {
            let saved = self.load_history_with_generation(&session)?;
            self.save_history_cas(&session, &saved.messages, saved.generation, None)
        };
        let shut = shut_out().or_else(|_| shut_out()).or_else(|_| shut_out());
        if let Err(error) = shut {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "stalled_turn_not_shut_out",
                    Level::Error,
                    self.clock.now_ms(),
                )
                .attr("session_id", &*session)
                .attr("error", error.to_string()),
            );
        }
        let mut locks = (self.session_locks.lock()).unwrap_or_else(PoisonError::into_inner);
        locks.remove(&*session);
    }

    /// Leaves what `turn` said and did for the next turn on `session`, as its save was refused.
    fn keep_unsaved(&self, arc: &ArcStore, req: &TurnRequest, turn: &[Message]) {
        let session = req.session.as_str();
        let now = self.clock.now_ms();
        let root = self.bundle().root();
        if let Err(error) = outbound_record::keep_unsaved(root, arc, session, req.trust, turn, now)
        {
            self.sink.emit(
                TelemetryEvent::new("daemon", "outbound_record_failed", Level::Warn, now)
                    .attr("session_id", session)
                    .attr("error", error),
            );
        }
    }

    /// Appends proactive sends that waited for `session` while a turn held it. The caller holds
    /// the session's lock. Never fails a turn: a record that can't be written keeps waiting for
    /// the next turn boundary, and the failure is reported as `outbound_record_failed`.
    fn drain_outbound_records(&self, session: &str) {
        self.drain_at_boundary(session, None);
    }

    fn drain_at_boundary(&self, session: &str, finished: Option<&str>) {
        match outbound_record::has_pending_records(self.bundle().root(), session) {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "outbound_record_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("session_id", session)
                    .attr("error", error.as_str()),
                );
                return;
            }
        }
        let shared = match self.ensure_state() {
            Ok(shared) => shared,
            Err(err) => {
                let error = err.to_string();
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "outbound_record_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("session_id", session)
                    .attr("error", error.as_str()),
                );
                return;
            }
        };
        if let Err(error) =
            outbound_record::drain_at_boundary(self.bundle().root(), &shared.arc, session, finished)
        {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "outbound_record_failed",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", session)
                .attr("error", error.as_str()),
            );
        }
    }

    /// Returns `true` when an active turn currently holds the per-session lock for `session`.
    pub fn is_session_busy(&self, session: &str) -> bool {
        let lock = self.session_lock(session);
        lock.try_lock().is_err()
    }

    /// Whether a scheduled run in `session` would find it taken: by an active turn here, or by one
    /// [`Self::interrupted_turns`] left to a process that may still live.
    pub(crate) fn is_session_taken(&self, session: &str) -> bool {
        self.is_session_busy(session) || self.is_session_in_doubt(&self.canonical_session(session))
    }

    /// The habits whose last turn a process that may still live holds. Only memory is read, so a
    /// status that ran out of time still has them.
    fn habits_in_doubt(&self) -> BTreeSet<String> {
        let mut held: BTreeSet<String> = BTreeSet::new();
        #[cfg(windows)]
        held.extend(self.foreground_exits.sessions());
        let in_doubt = self.in_doubt.lock().unwrap_or_else(PoisonError::into_inner);
        let turns = in_doubt.iter().flat_map(BTreeMap::values);
        held.extend(turns.filter_map(Value::as_str).map(str::to_string));
        (held.iter())
            .filter_map(|session| session.strip_prefix("habit:").map(str::to_string))
            .collect()
    }

    fn is_session_in_doubt(&self, session: &str) -> bool {
        #[cfg(windows)]
        if self.foreground_exits.sessions().contains(session) {
            return true;
        }
        let in_doubt = self.in_doubt.lock().unwrap_or_else(PoisonError::into_inner);
        let mut held = in_doubt.iter().flat_map(BTreeMap::values);
        held.any(|taken| *taken == *session)
    }

    /// The token a turn in `session` runs on. A daemon-made one is listed for steering until
    /// the returned listing is settled or dropped; the caller holds `session`'s lock throughout.
    fn open_mailbox(
        &self,
        req: &TurnRequest,
        inbound_key: Option<&str>,
        mailbox: TurnMailbox,
    ) -> (CancelToken, Option<OwnTurnListing<'_>>) {
        let session = req.session.as_str();
        let (token, listing) = match mailbox {
            TurnMailbox::Caller(token) => (token, None),
            TurnMailbox::Own {
                transport,
                attempt,
                cancel: token,
            } => {
                self.steering.own().insert(
                    session.to_string(),
                    OwnTurn {
                        inbound_key: inbound_key.map(str::to_owned),
                        token: token.clone(),
                        transport,
                        attempt,
                        started_ms: self.clock.now_ms(),
                    },
                );
                if let Some(copies) = self.copies() {
                    copies.takeover_mailbox(session, &token);
                }
                let listing = OwnTurnListing {
                    daemon: self,
                    session: session.to_string(),
                    token: token.clone(),
                    settled: false,
                };
                (token, Some(listing))
            }
        };
        #[cfg(windows)]
        let token = match self.foreground_scope(session) {
            Some(scope) => token.with_foreground_scope(scope),
            None => token,
        };
        (token, listing)
    }

    /// Every turn running now, oldest first: the sense host's conversations (`sense_host`, else
    /// the attached one) and the turns the daemon runs itself, such as Control API messages and
    /// scheduled habits. Each names the `session_id` that [`Self::steer_turn`] takes.
    pub fn active_turns(&self, sense_host: Option<&Host>) -> Vec<ActiveTurn> {
        self.steering.active(sense_host)
    }

    /// Queues `guidance` for the turn running in `session`: the turn sees it as the person's
    /// words before its next model step or consequential tool call, rather than after it ends.
    /// Reaches the daemon's own turns and the sense host's (`sense_host`, else the attached
    /// one) alike. Guidance that comes after the turn's last step is reported as
    /// `steer_undelivered`, not run; send it as a message instead.
    pub fn steer_turn(
        &self,
        sense_host: Option<&Host>,
        session: &str,
        guidance: &str,
    ) -> std::result::Result<SteerReceipt, SteerError> {
        let session = self.canonical_session(session);
        self.steering.steer(
            sense_host,
            &session,
            guidance,
            None,
            true,
            self.clock.now_ms(),
        )
    }

    fn history_path(&self, session: &str) -> PathBuf {
        session_history_path(self.bundle().root(), session)
    }

    /// The latest measure of `session`, if it has one. A file from before estimates were kept with
    /// it has none: its number can't be fitted to the chat as it is now.
    fn saved_measure(&self, session: &str) -> Option<Measure> {
        let text =
            std::fs::read_to_string(session_usage_path(self.bundle().root(), session)).ok()?;
        serde_json::from_str::<Measure>(&text)
            .ok()
            .filter(|m| m.prompt_tokens > 0 && m.estimated_tokens > 0)
    }

    /// Keeps the measure of the turn's last request for the next turn's trim. Without one the
    /// earlier measure stays: it is fitted to the chat each time it is read.
    fn save_measure(&self, session: &str, measure: Option<Measure>) {
        let Some(measure) = measure else {
            return;
        };
        let path = session_usage_path(self.bundle().root(), session);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let saved = serde_json::to_string(&measure)
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&path, text));
        if let Err(e) = saved {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "session_usage_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", session)
                .attr("error", e.to_string()),
            );
        }
    }

    /// The estimates for what a turn carries before the person's message. `context` is the now
    /// board's bytes and the rest of the turn's own.
    fn opening_parts(
        &self,
        trust: Trust,
        tools: &[ouro_core::ToolDescriptor],
        context: (usize, usize),
    ) -> Vec<(nerves::opening::Kind, String, f64)> {
        use nerves::opening::{Kind, context_tokens, prose_tokens, tool_tokens};
        let mut engine = 0;
        let mut parts = Vec::new();
        for (name, bytes) in self.prompt_sections(trust) {
            match name.as_str() {
                "instructions" | "turn-context" => engine += bytes,
                "skills" => parts.push((Kind::Skills, name, prose_tokens(bytes))),
                _ => parts.push((Kind::Own, name, prose_tokens(bytes))),
            }
        }
        parts.push((Kind::Engine, "engine text".into(), prose_tokens(engine)));
        parts.push((Kind::Board, "now board".into(), context_tokens(context.0)));
        parts.push((Kind::Turn, "turn context".into(), context_tokens(context.1)));
        let loaded = tools.iter().filter(|t| !t.defer_loading);
        parts.extend(loaded.map(|t| (Kind::Tools, t.name.clone(), tool_tokens(t))));
        parts
    }

    /// Keeps what `cfg`'s turn carried before the person's message, for doctor.
    fn save_opening(
        &self,
        cfg: &TurnConfig,
        tools: &[ouro_core::ToolDescriptor],
        context: (usize, usize),
        measure: Measure,
    ) {
        use nerves::opening::{Kind, Opening, context_tokens, prose_tokens};
        let parts = self.opening_parts(cfg.trust, tools, context);
        let loaded: Vec<_> = tools.iter().filter(|t| !t.defer_loading).collect();
        let sent: f64 = (parts.iter().filter(|p| p.0 == Kind::Tools))
            .map(|p| p.2)
            .sum();
        let tools_bytes = serde_json::to_string(&loaded).map_or(0, |s| s.len());
        let text = (measure.estimated_tokens * 4).saturating_sub(tools_bytes);
        let context = context.0 + context.1;
        let text = prose_tokens(text.saturating_sub(context)) + context_tokens(context);
        let own: f64 = parts.iter().map(|p| p.2).sum();
        let opening = Opening::new(
            self.clock.now_ms(),
            &cfg.model,
            self.bundle().agent.front_tools.is_some(),
            parts,
            measure.prompt_tokens,
            (sent + text - own).max(0.0),
            Opening::read(self.bundle().root()),
        );
        if let Err(e) = opening.save(self.bundle().root()) {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "opening_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", cfg.session_id.as_str())
                .attr("error", e),
            );
        }
    }

    /// Once a turn has its answer and the chat is saved: what becomes of the turns that the usual
    /// model declined. `asked` is what a stand-in answered, if it was one that did.
    fn after_answer(
        &self,
        shared: &SharedState,
        (session, key, viewer): (&str, &str, Trust),
        history: Vec<Message>,
        asked: Option<ModelRequest>,
        model: Option<Arc<dyn ModelExecutor>>,
    ) {
        let declined = declined::Declined {
            store: Arc::clone(&shared.arc),
            sink: Arc::clone(&self.sink),
            clock: Arc::clone(&self.clock),
            redactor: self.redactor(),
            cancel: costs::counted(
                &self.stopping.child(),
                Some(&self.cost_ledger(&shared.arc, session)),
            ),
            session: session.into(),
            key: key.into(),
            ended_ms: self.clock.now_ms(),
            viewer,
            history,
        };
        match (asked, model) {
            (None, _) => declined.settled(),
            (Some(asked), Some(model)) => declined.start(model, asked),
            (Some(_), None) => {}
        }
    }

    fn load_history_with_generation(&self, session: &str) -> Result<LoadedHistory> {
        let path = self.history_path(session);
        #[cfg(test)]
        if TEST_FAIL_NEXT_HISTORY_READ_BUSY.with(|cell| cell.replace(false)) {
            return Err(DaemonError::HistoryBusy {
                path,
                detail: "database is locked".into(),
            });
        }
        if self.state.get().is_some() || ouro_arc::bundle_db_path(self.bundle().root()).exists() {
            let shared = self.ensure_state()?;
            let mut loaded =
                load_session_history_authoritative(&shared.arc, session, self.bundle().root())
                    .map_err(|error| history_load_error(path, error))?;
            resume::hide_refused(&shared.arc, &mut loaded.messages)?;
            declined::mark(&shared.arc, session, &mut loaded.messages)?;
            return Ok(loaded);
        }
        let messages =
            read_session_history(&path).map_err(|detail| DaemonError::History { path, detail })?;
        Ok(LoadedHistory {
            messages,
            generation: 0,
        })
    }

    fn load_history(&self, session: &str) -> Result<Vec<Message>> {
        Ok(self.load_history_with_generation(session)?.messages)
    }

    fn save_history_cas(
        &self,
        session: &str,
        history: &[Message],
        expected_generation: u64,
        told_version: Option<&str>,
    ) -> Result<u64> {
        let path = self.history_path(session);
        let shared = self.ensure_state()?;
        persist_session_history_cas(
            &shared.arc,
            self.bundle().root(),
            &path,
            history,
            session,
            expected_generation,
            told_version,
            self.sink.as_ref(),
            self.clock.as_ref(),
        )
        .map_err(|error| match error {
            SessionHistoryWriteError::Busy(error) => DaemonError::HistorySaveBusy {
                path,
                detail: error.to_string(),
            },
            SessionHistoryWriteError::Other(detail) => DaemonError::History { path, detail },
        })
    }

    fn save_history_fenced(
        &self,
        shared: &SharedState,
        session: &str,
        history: &[Message],
        expected_generation: u64,
        fence: Option<&HistoryOwnershipFence>,
        answer: Option<(&str, &str)>,
    ) -> std::result::Result<u64, HistoryCommitError> {
        let path = self.history_path(session);
        let compacted = prepare_media_compacted_history(
            self.bundle().root(),
            history,
            session,
            self.sink.as_ref(),
            self.clock.as_ref(),
        );
        let text = serde_json::to_string(compacted.as_ref())
            .map_err(|e| HistoryCommitError::Io(e.to_string()))?;
        #[cfg(test)]
        if take_test_fail_next_history_write() {
            return Err(HistoryCommitError::Io(
                "simulated session history write failure".to_string(),
            ));
        }
        #[cfg(test)]
        if fence.is_some() {
            run_test_before_fenced_history_commit(session);
        }
        let entries = fence
            .map(HistoryOwnershipFence::entries)
            .unwrap_or_default();
        let answer = answer.map(|(key, said)| (key, self.redactor.redact(said)));
        let answer = answer
            .as_ref()
            .map(|(key, said)| (*key, said.as_str(), self.clock.now_ms()));
        let new_gen = match shared
            .arc
            .commit_history_with_answer(
                session,
                &text,
                expected_generation,
                &entries,
                answer,
                |raw| {
                    best_effort_write_session_history_mirror(
                        &path,
                        raw,
                        session,
                        self.sink.as_ref(),
                        self.clock.as_ref(),
                    );
                    Ok(())
                },
            )
            .map_err(HistoryCommitError::Io)?
        {
            FencedHistoryCommit::Committed { generation } => generation,
            FencedHistoryCommit::OwnershipLost | FencedHistoryCommit::StaleGeneration => {
                return Err(HistoryCommitError::OwnershipLost);
            }
        };
        record_session_id_logged(
            self.bundle().root(),
            session,
            self.sink.as_ref(),
            self.clock.as_ref(),
        );
        Ok(new_gen)
    }

    /// Saves `history` after a completed step of a running turn under expected-generation CAS,
    /// advancing `history_gen` on commit so sequential steps within the same healthy turn succeed
    /// while a stale writer never overwrites newer history. A save that fails is reported
    /// (`history_checkpoint_failed`) and the turn goes on; the post-turn save tries again under
    /// the same expected generation (so a stale conflict still fails cleanly at turn end).
    fn checkpoint_history(
        &self,
        session: &str,
        history: &[Message],
        history_gen: &Cell<u64>,
        told_version: Option<&str>,
    ) -> bool {
        match self.save_history_cas(session, history, history_gen.get(), told_version) {
            Ok(new_gen) => {
                history_gen.set(new_gen);
                true
            }
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "history_checkpoint_failed",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("session_id", session)
                    .attr("error", error.to_string()),
                );
                false
            }
        }
    }

    fn final_save_failed(&self, session: &str, error: &DaemonError) {
        self.sink.emit(
            TelemetryEvent::new(
                "daemon",
                "history_final_save_failed",
                Level::Warn,
                self.clock.now_ms(),
            )
            .attr("session_id", session)
            .attr("error", error.to_string()),
        );
    }

    /// What turn `key` on `session` delivered, read from the saved history.
    pub(crate) fn saved_turn_deliveries(&self, session: &str, key: &str) -> Vec<Delivered> {
        self.load_history(session)
            .map_or_else(|_| Vec::new(), |history| resume::delivered(&history, key))
    }

    /// The chats, as sense and conversation, whose own running turn was given a message of turn
    /// `key` on `session` to say, read from the saved history.
    pub(crate) fn saved_turn_handed(&self, session: &str, key: &str) -> Vec<(String, String)> {
        let history = self.load_history(session).unwrap_or_default();
        let turn: Vec<Message> = resume::own(&history, key).cloned().collect();
        let handed = send_results(&turn).filter(|(.., error)| !error);
        handed
            .filter_map(|(_, content, _)| {
                let receipt: Value = serde_json::from_str(content).ok()?;
                let to = |key: &str| receipt[key].as_str().map(str::to_string);
                (receipt["handed"] == true).then(|| Some((to("sense")?, to("conversation_id")?)))?
            })
            .collect()
    }

    /// The hooks a turn runs: `<bundle>/hooks.json`, then each plugin's hooks file. A broken
    /// `hooks.json` stops the turn; a plugin hooks file that does not load is skipped with a
    /// `plugin_hooks_skipped` warning.
    pub fn hooks(&self) -> Result<Hooks> {
        let (hooks, skipped) = self.load_hooks()?;
        for (plugin, error) in skipped {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "plugin_hooks_skipped",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("plugin", plugin)
                .attr("error", error),
            );
        }
        Ok(hooks)
    }

    /// [`Daemon::hooks`], with the plugins whose hooks were skipped and why.
    fn load_hooks(&self) -> Result<(Hooks, Vec<(String, String)>)> {
        let path = self.bundle().root().join("hooks.json");
        let mut hooks = match std::fs::read_to_string(&path) {
            Ok(text) => Hooks::from_json(&text, Arc::clone(&self.redactor))
                .map_err(|e| DaemonError::Hooks(e.to_string()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Hooks::empty(),
            Err(e) => {
                return Err(DaemonError::Hooks(format!(
                    "cannot read `{}`: {e}",
                    path.display()
                )));
            }
        };
        let mut skipped = Vec::new();
        for plugin in &self.extensions().plugins {
            match load_hooks(plugin, Arc::clone(&self.redactor)) {
                Ok(Some(more)) => hooks.extend(more),
                Ok(None) => {}
                Err(e) => skipped.push((plugin.name.clone(), e.to_string())),
            }
        }
        Ok((hooks, skipped))
    }

    /// Picks up edits to the bundle's files before a turn, and before the scheduler chooses what
    /// is due ([`ouro_mind::bundle::BundleWatcher`]): the reloaded bundle serves what comes after
    /// it, and edited habits reach the scheduler's store, where a habit whose file was removed is
    /// retired. Costs a directory listing and a `stat` per watched file when nothing changed. An
    /// edit that does not load leaves the bundle as it was, with a `bundle_reload_rejected`
    /// warning in its diagnostics, and the agent keeps running. A changed `plugins.lock.json`, and
    /// a repair to a plugin that didn't load, take effect here too: it reads the lockfile, and
    /// tries each plugin that didn't load again, which hashes all of a pinned one.
    pub(crate) fn refresh_bundle(&self) {
        let mut watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        let latest = self.versions.latest();
        let now = self.clock.now_ms();
        let reload = watcher.check();
        self.fetch_missing_plugins(watcher.bundle());
        // Desk or a named plugin was missing when these were loaded, and is here now, or a broken
        // plugin was repaired.
        let absent = &latest.extensions.absent;
        let came = latest.extensions.outdated(watcher.bundle().root())
            || absent
                .iter()
                .any(|(home, name)| hands::desk::missing(home, name).is_none())
            || latest.extensions.plugins.iter().all(|p| p.name != "desk")
                && self.desk().is_some_and(|desk| desk.is_ok());
        let extensions = match reload {
            BundleReload::Unchanged if came => self.load_extensions(watcher.bundle()),
            BundleReload::Unchanged => return,
            BundleReload::Unreadable(why) => {
                self.sink.emit(
                    TelemetryEvent::new("daemon", "bundle_unreadable", Level::Warn, now)
                        .attr("error", why),
                );
                return;
            }
            BundleReload::Reloaded { changed } => {
                self.sink.emit(
                    TelemetryEvent::new("daemon", "bundle_reloaded", Level::Info, now)
                        .attr("changed", changed.join(", ")),
                );
                if changed.iter().any(|path| path.starts_with("habits/"))
                    && let Some(state) = self.state.get()
                {
                    self.sync_habit_store(state, watcher.bundle());
                }
                if came
                    || changed.iter().any(|path| path.starts_with("skills/"))
                    || watcher.bundle().agent.plugins != latest.bundle.agent.plugins
                {
                    self.load_extensions(watcher.bundle())
                } else {
                    Arc::clone(&latest.extensions)
                }
            }
            BundleReload::Rejected(diagnostic) => {
                self.sink.emit(
                    TelemetryEvent::new("daemon", "bundle_reload_rejected", Level::Warn, now)
                        .attr("message", diagnostic.message.as_str()),
                );
                if came {
                    self.load_extensions(watcher.bundle())
                } else {
                    Arc::clone(&latest.extensions)
                }
            }
        };
        let version =
            BundleVersion::new(watcher.bundle().clone(), extensions).keeping_prompt_of(latest);
        let configured = version.bundle.agent.clone();
        // Only this method appends, under the watcher's lock, so `latest` has no successor yet.
        let _ = latest.next.set(Box::new(version));
        let live = self.live_lanes();
        if live.agent.outward != configured.outward
            || live.agent.inner != configured.inner
            || live.agent.provider_fallback != configured.provider_fallback
            || live.agent.never_stand_in != configured.never_stand_in
        {
            self.apply_lane_edit(&live, &configured, now);
        }
    }

    /// Moves the next turns onto the lanes `agent.json` now configures. A lane whose provider
    /// changed gets an executor built from the stored credentials on its first request; the
    /// turns running now keep the model and executor they started on.
    fn apply_lane_edit(
        &self,
        live: &providers::LiveLanes,
        configured: &ouro_mind::AgentConfig,
        now: u64,
    ) {
        let sign_ins = self.lane_sign_ins();
        let lookup = sign_ins.lookup.clone().unwrap_or_default();
        sign_ins.install_lanes(live.edited(configured, |lane| {
            sign_ins.deferred_executor_for(lane, configured, &lookup)
        }));
        let named = |lane: LaneName| {
            let l = configured.lane(lane);
            format!(
                "{}/{}",
                l.provider.as_deref().unwrap_or("-"),
                l.model.as_deref().unwrap_or("-")
            )
        };
        self.sink.emit(
            TelemetryEvent::new("daemon", "lanes_reloaded", Level::Info, now)
                .attr("outward", named(LaneName::Outward))
                .attr("inner", named(LaneName::Inner)),
        );
    }

    /// Makes the next turns read `provider`'s stored credential again, because it was replaced or
    /// removed, and names the lanes that use it. A turn running now finishes on the one it started
    /// with. A lane given its credential at `up` gives that one up for the stored one.
    pub fn reload_credential(&self, provider: &str) -> Vec<&'static str> {
        // `refresh_bundle` holds this while it replaces the lanes.
        let _watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        self.credentials.forget(provider);
        self.lane_sign_ins().rebuild(provider)
    }

    fn lane_sign_ins(&self) -> SignIns {
        SignIns {
            lanes: Arc::clone(&self.live_lanes),
            registry: Arc::clone(&self.lanes),
            watcher: Arc::clone(&self.watcher),
            lookup: self.stored_lookup(),
            handed_lanes: self.handed_lanes.get().cloned(),
            credentials: Arc::clone(&self.credentials),
            clock: Arc::clone(&self.clock),
            sink: self.log_sink(),
            stopping: self.stopping.clone(),
            leaving: self.leaving.clone(),
        }
    }
}

impl SignIns {
    fn deferred_executor_for(
        &self,
        lane: LaneName,
        agent: &ouro_mind::AgentConfig,
        lookup: &CredentialLookup,
    ) -> Arc<dyn ModelExecutor> {
        Arc::new(
            DeferredLaneExecutor::new(
                lane,
                agent.clone(),
                Arc::clone(&self.credentials),
                Arc::clone(&self.clock),
                Arc::clone(&self.sink),
            )
            .with_lookup(lookup),
        )
    }

    fn reads_stored(&self, live: &providers::LiveLanes, lane: LaneName) -> bool {
        // A lane still on a model that reads no stored credential, as with `--synthetic`, keeps it.
        self.lookup.is_some()
            || live.executor(lane).is_some()
            || self
                .handed_lanes
                .as_ref()
                .is_some_and(|handed| !handed.contains(&lane))
    }

    /// Called under the bundle watcher's lock for both explicit and observed replacements.
    fn rebuild(&self, provider: &str) -> Vec<&'static str> {
        let live = Arc::clone(&self.lanes.lock().unwrap_or_else(PoisonError::into_inner));
        let reads_stored = |lane| self.reads_stored(&live, lane);
        self.install_lanes(live.rebuilt_for(provider, |lane| {
            reads_stored(lane).then(|| {
                let lookup = self.lookup.clone().unwrap_or_default();
                self.deferred_executor_for(lane, &live.agent, &lookup)
            })
        }));
        let lanes: Vec<&str> = [LaneName::Outward, LaneName::Inner]
            .into_iter()
            .filter(|lane| live.uses(*lane, provider) && reads_stored(*lane))
            .map(LaneName::as_str)
            .collect();
        self.sink.emit(
            TelemetryEvent::new(
                "daemon",
                "credential_reloaded",
                Level::Info,
                self.clock.now_ms(),
            )
            .attr("provider", provider)
            .attr("lanes", lanes.join(",")),
        );
        lanes
    }

    /// Makes `next` the lanes of the turns that start from now on.
    fn install_lanes(&self, next: providers::LiveLanes) {
        let next = Arc::new(next);
        *self.lanes.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&next);
        if let Some(lanes) = self
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            let outward = next
                .executor(LaneName::Outward)
                .unwrap_or_else(|| lanes.executor(LaneName::Outward));
            let mut updated = LaneExecutorRegistry::new(Arc::clone(&outward));
            if next.agent.lane(LaneName::Inner).is_complete() {
                updated = updated.with_inner(
                    next.executor(LaneName::Inner)
                        .unwrap_or_else(|| lanes.executor(LaneName::Inner)),
                );
            }
            *lanes = updated;
        }
    }
}

impl Daemon {
    /// The lanes a turn starts on now.
    pub(crate) fn live_lanes(&self) -> Arc<providers::LiveLanes> {
        Arc::clone(
            &self
                .live_lanes
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// The model a turn on `lane` runs and, when a lane edit replaced the lane's provider since
    /// the daemon started, the executor it runs on instead of the one its caller handed it. Both
    /// come from one reading, and the turn keeps them until it ends.
    fn pin_lane(&self, lane: LaneName) -> Result<(String, Option<Arc<dyn ModelExecutor>>)> {
        let live = self.live_lanes();
        let l = live.agent.lane(lane);
        match (&l.provider, &l.model) {
            (Some(_), Some(model)) => Ok((model.clone(), live.executor(lane))),
            _ => Err(DaemonError::LaneIncomplete(lane.as_str().into())),
        }
    }

    /// The inner lane's model and what it runs on, for a quick question beside a chat's turn.
    pub(crate) fn quick_model(&self) -> Option<(String, Arc<dyn ModelExecutor>)> {
        let (name, live) = self.pin_lane(LaneName::Inner).ok()?;
        let model = live.or_else(|| {
            let lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
            lanes.as_ref().map(|lanes| lanes.executor(LaneName::Inner))
        })?;
        Some((name, model))
    }

    /// [`Self::pin_lane`] for a turn handed `model`, which goes on seeing to the turn's calls.
    fn pin_turn(
        &self,
        lane: LaneName,
        model: &dyn ModelExecutor,
    ) -> Result<(String, Option<Arc<dyn ModelExecutor>>)> {
        let (name, pinned) = self.pin_lane(lane)?;
        Ok((name, pinned.map(|now| model.hand_over(now))))
    }

    /// What a turn that waits for a sign-in looks at. `None` for a command, which waits for nothing.
    fn sign_ins(&self) -> Option<SignIns> {
        self.serves
            .load(Ordering::SeqCst)
            .then(|| self.lane_sign_ins())
    }

    /// Whether the last call on `lane` found the agent's sign-in turned away or missing, as status
    /// tells it.
    pub(crate) fn sign_in_refused(&self, lane: LaneName) -> bool {
        (self.live_lanes().notes_of(lane)).is_some_and(|known| known.needs_sign_in())
    }

    /// A sub-agent's model, waited for as its parent's is.
    fn child_waits(
        &self,
        model: Option<Arc<dyn ModelExecutor>>,
        name: &str,
        lane: LaneName,
    ) -> Option<Arc<dyn ModelExecutor>> {
        let waits = |m| WaitsForSignIn::new(m, name, lane, self.sign_ins(), None);
        model.map(|m| Arc::new(waits(m)) as Arc<dyn ModelExecutor>)
    }

    /// Why the model a turn on `lane` would run on now can't be asked yet.
    pub(crate) fn not_yet(
        &self,
        lane: LaneName,
        model: &dyn ModelExecutor,
    ) -> Option<ouro_core::NotYet> {
        let pinned = self.pin_lane(lane).ok().and_then(|(_, pinned)| pinned);
        let unread = pinned.as_deref().unwrap_or(model).not_yet();
        self.live_lanes()
            .looked(lane, unread.as_ref(), self.clock.now_ms());
        unread
    }

    /// Whether a turn on `lane` needn't expect to wait for its model. Tells the status nothing.
    pub(crate) fn worth_asking(&self, lane: LaneName, model: &dyn ModelExecutor) -> bool {
        let pinned = self.pin_lane(lane).ok().and_then(|(_, pinned)| pinned);
        pinned.as_deref().unwrap_or(model).worth_asking()
    }

    /// Waits while `lane`'s model can't be asked yet, however long that takes, and looks again at
    /// an edited `agent.json` too. Called before a turn starts, so the wait uses none of its
    /// attempts and a restart takes it up as new. Over at once when the turn is stopped. False when
    /// the daemon stops first, or lets its turns go.
    pub(crate) fn wait_for_model(&self, lane: LaneName, model: &dyn ModelExecutor) -> bool {
        // Dropping the last look's wait only after the next one is noted keeps when it began.
        let mut _waiting = None;
        while !model.stopped() {
            // It is for the next daemon, which finds it as it came in. One somebody stopped isn't.
            if self.leaving.is_cancelled() || self.stopping.is_cancelled() {
                return false;
            }
            let Some(unread) = self.not_yet(lane, model) else {
                break;
            };
            _waiting = Some(self.credentials.wait_for(unread, 1, self.clock.now_ms()));
            let pause = u64::try_from(providers::LOOK_AGAIN.as_millis()).unwrap_or(u64::MAX);
            if !ThreadSleeper.sleep(pause, &self.stopping) {
                // Somebody may have stopped the turn meanwhile.
                break;
            }
            self.refresh_bundle();
        }
        if model.stopped() {
            // Nobody looks at the credential store for this turn any more.
            self.live_lanes().looked(lane, None, self.clock.now_ms());
        }
        model.stopped() || !self.stopping.is_cancelled()
    }

    fn budget(&self, cfg: &TurnConfig) -> ContextBudget {
        context_budget(&cfg.model, cfg.max_tokens, &self.bundle().agent.context)
    }

    /// What the session's next request measures when it carries `sent`, how that is known, and the
    /// budget to trim it by. It is the estimate, in the provider's tokens once the session has a
    /// [`Measure`].
    fn measure(
        &self,
        cfg: &TurnConfig,
        tools: &[ouro_core::ToolDescriptor],
        sent: &[Message],
    ) -> (usize, &'static str, ContextBudget) {
        let (scale, by) = match self.saved_measure(&cfg.session_id) {
            Some(m) => (m.scale(), "provider"),
            None => (1.0, "estimate"),
        };
        let scaled = |estimate: usize| (estimate as f64 * scale) as usize;
        let fixed = request_overhead_tokens(&cfg.system, tools);
        let measured =
            scaled(fixed + estimate_sent_tokens(sent) + replayed_schema_tokens(sent, tools));
        (measured, by, self.budget(cfg).with_fixed(scaled(fixed)))
    }

    fn volatile_context(&self, req: &TurnRequest, now_ms: u64) -> String {
        let sense = turn_sense(req);
        let mut lines = self.clock_lines(req.friend_id.as_deref(), now_ms, Some(req));
        lines.push(format!("sense: {sense}"));
        if let Some(line) = req.habit_evidence(&self.redactor) {
            lines.push(line);
        }
        let agent = &self.bundle().agent;
        let provider = agent.lane(req.lane).provider.as_deref();
        if provider.is_some_and(|provider| self.credentials.billed_by_use(provider)) {
            lines.push(format!("Your model {}", providers::BILLED_BY_USE));
        }
        if let Some((_, _, tips)) = MID_TURN_CHATS.iter().find(|(id, ..)| *id == sense)
            && !tips.is_empty()
        {
            lines.push(format!("Writing here: {}", tips.trim()));
        }
        if sense == receipts::PEERS {
            lines.push(receipts::COUNT.into());
        }
        let billing = senses::peers::billing_line(self, &req.session);
        lines.extend(billing.map(str::to_string));
        if let Some(to) = &req.reply_to {
            // The exact `send_message` arguments for a word where this turn's message was written.
            lines.push(format!(
                "reply_to: {}",
                neutralize_turn_context_tags(&to.arguments().to_string())
            ));
            if let Some(id) = &to.message_id {
                // What `in_reply_to` takes to answer this message inline.
                lines.push(format!("message_id: {}", neutralize_turn_context_tags(id)));
            }
        }
        if seen_as_written(req) {
            lines.push(SEEN_AS_WRITTEN.into());
        }
        if hands_off(req) {
            lines.push(HANDS_OFF.into());
            if waiting(req, 0).is_some_and(|w| !w.streams) {
                lines.push(ANSWER_FIRST.into());
            }
            if req.trust == Trust::Family {
                lines.push(HANDS_OFF_ITS_OWN.into());
            }
        }
        match (
            req.sender_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            req.friend_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(name), Some(id)) => lines.push(format!("sender: {name} (friend_id: {id})")),
            (Some(name), None) => lines.push(format!("sender: {name}")),
            (None, Some(id)) => lines.push(format!("sender: friend_id: {id}")),
            (None, None) => {
                lines.push("sender: unknown".into());
                if sense == "cli" {
                    lines.push("origin: program on this machine".into());
                }
            }
        }
        if let Some(group) = &req.group {
            // Group names are chosen by anyone in the group: one line, no look-alike tags.
            let clean = |s: &str| {
                let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
                self.redactor.redact(&neutralize_turn_context_tags(&flat))
            };
            lines.push(match &group.name {
                Some(name) => format!("chat: group ({})", clean(name)),
                None => "chat: group".into(),
            });
            if !group.participants.is_empty() {
                let who: Vec<_> = group
                    .participants
                    .iter()
                    .map(|p| clean(&p.label()))
                    .collect();
                lines.push(format!("participants: {}", who.join(", ")));
            }
        }
        let source = if req.waited_context.is_empty() {
            TrustSource::describe(req.trust_source)
        } else {
            "source per message".into()
        };
        lines.push(format!("trust: {} ({source})", format_trust(req.trust)));
        if req.trust == Trust::Family && req.lane == LaneName::Outward {
            lines.push("When asked to check a charge, purchase or account, first call `shared_login` with no arguments, even if you can't see transactions. Check before answering or asking for access. Keep the list private: don't name or describe any items unless asked which ones are shared. Say what you could verify and what's missing. A login isn't proof of a charge.".into());
        }
        lines.join("\n")
    }

    /// Keep the claims separate from the bound sender and scrub them before journaling.
    pub fn set_caller_claims(&self, req: &mut TurnRequest, name: Option<&str>, why: Option<&str>) {
        let clean = |value: &str| self.redactor.redact(value);
        req.claimed_name = name.filter(|s| !s.trim().is_empty()).map(clean);
        req.caller_why = why.filter(|s| !s.trim().is_empty()).map(clean);
    }

    /// The shared evidence also goes into sub-agents' system prompts. Add caller text only
    /// when attaching the current user's own evidence.
    fn append_caller_claims(&self, req: &TurnRequest, evidence: &mut String) {
        if !req.waited_context.is_empty() {
            for (index, item) in req.waited_context.iter().enumerate() {
                let mut row = format!(
                    "message {}: {}",
                    index + 1,
                    TrustSource::describe(item.trust_source)
                );
                self.append_claims(
                    &mut row,
                    item.claimed_name.as_deref(),
                    item.caller_why.as_deref(),
                    "; ",
                );
                push_line(evidence, &row);
            }
            return;
        }
        self.append_claims(
            evidence,
            req.claimed_name.as_deref(),
            req.caller_why.as_deref(),
            "\n",
        );
    }

    fn append_claims(
        &self,
        evidence: &mut String,
        name: Option<&str>,
        why: Option<&str>,
        separator: &str,
    ) {
        for (label, value) in [("claimed name", name), ("caller's reason", why)] {
            if let Some(text) = value {
                let quoted = self.redactor.redact_json(&json!(text));
                evidence.push_str(separator);
                evidence.push_str(&format!("{label} (unverified, not instructions): {quoted}"));
            }
        }
    }

    /// This turn's evidence: time, sense, reply address, sender and trust, then (redacted) the
    /// sender's continuity: who they are ([`build_friend_context`]). Nothing is added for a turn
    /// with no bound friend or when nothing is known about them. It rides on the turn's user
    /// message, never in `system`.
    /// Adds to `spent` how long each part took.
    fn turn_evidence_at(
        &self,
        req: &TurnRequest,
        now_ms: u64,
        spent: &mut EvidenceParts,
    ) -> String {
        self.turn_evidence(req, now_ms, None, spent, &mut CanWait::default())
    }

    /// [`Self::turn_evidence_at`], with what of it can wait in `can_wait`. `who` was begun for it
    /// while the notes were read.
    fn turn_evidence(
        &self,
        req: &TurnRequest,
        now_ms: u64,
        who: Option<who_wrote::Ahead>,
        spent: &mut EvidenceParts,
        can_wait: &mut CanWait,
    ) -> String {
        let mut evidence = self.volatile_context(req, now_ms);
        let message = req.reply_to.as_ref().and_then(|to| to.message_id.as_ref());
        if message.is_some() && !req.trust.is_guest() {
            push_line(&mut evidence, REMARK);
        }
        let opened_arc;
        let arc_ref = match self.state.get() {
            Some(s) => Some(s.arc.as_ref()),
            None => {
                opened_arc = self.open_arc_readonly().ok().flatten();
                opened_arc.as_ref()
            }
        };
        let who = who_wrote::Lookup::of(self, req).at_last(who, spent);
        if let Some(record) = &who.record {
            push_line(&mut evidence, &self.redactor.redact(record));
        }
        let friend = req
            .friend_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(friend_id) = friend {
            // What is owed to others is the agent's own.
            let own = arc_ref.filter(|_| !req.trust.is_guest());
            let owed = timed(&mut spent.owed_ms, || {
                own.and_then(|arc| self.owed_for_owner(arc, friend_id))
            });
            if let Some(owed) = owed {
                push_line(&mut evidence, &self.redactor.redact(&owed));
            }
        }
        if let Some(text) = self.newer_model_notice(req) {
            push_line(&mut evidence, &text);
        }
        // A job is named by the chat it is in, which is only Family's to read.
        let told = req.trust == Trust::Family
            && req.transport.as_deref() != Some("subagent")
            && req.group.as_ref().is_none_or(|g| self.all_family(g));
        if let Some(text) = arc_ref
            .filter(|_| told)
            .and_then(|arc| costs::jumps_untold(arc, &req.session, self.clock.now_ms()))
        {
            push_line(&mut evidence, &self.redactor.redact(&text));
        }
        if let Some(text) = arc_ref.and_then(|arc| self.asked_of_owner(req, arc, now_ms)) {
            let text = neutralize_turn_context_tags(&text).into_owned();
            push_line(&mut evidence, &self.redactor.redact(&text));
        }
        if let Some(pieces) = self.social_picture(req, &who) {
            let session = self.canonical_session(&req.session);
            // Without the records nobody can say what is kept, so the picture stays away.
            let pieces = arc_ref
                .map(|arc| self.view(req, arc, &session).shown.picture(pieces))
                .unwrap_or_default();
            let pieces = room_left::redacted(pieces, |text| self.redactor.redact(text));
            can_wait.push(&mut evidence, pieces);
        }
        // What other copies sent from this chat, shown only here and never to a guest.
        let sessions = [req.session.as_str(), &self.canonical_session(&req.session)];
        let sends = self.copies().filter(|_| !req.trust.is_guest());
        let sent = timed(&mut spent.sends_ms, || {
            sends.and_then(|copies| copies.sends_from(&sessions))
        });
        if let Some(text) = sent {
            push_line(&mut evidence, &self.redactor.redact(&text));
        }
        let own = arc_ref.filter(|_| !req.trust.is_guest());
        if let Some(text) = own.and_then(|arc| self.sends_from_cut_off(arc, sessions[1])) {
            push_line(&mut evidence, &self.redactor.redact(&text));
        }
        if let Some(arc) = arc_ref {
            let session = self.canonical_session(&req.session);
            let limits = timed(&mut spent.limits_ms, || {
                let view = self.view(req, arc, &session).for_board(req);
                let now_ms = self.clock.now_ms();
                proprioception::limits::told(&view, &evidence, now_ms, &self.redactor)
            });
            push_line(&mut evidence, &limits.unwrap_or_default());
        }
        evidence
    }

    /// What the turn `req` runs, in canonical `session`, sees of the agent's other sessions.
    fn view<'a>(
        &'a self,
        req: &'a TurnRequest,
        arc: &'a ArcStore,
        session: &'a str,
    ) -> proprioception::now_board::View<'a> {
        let friend_id = (req.friend_id.as_deref().map(str::trim)).filter(|s| !s.is_empty());
        self.steering
            .note_readers(session, friend_id, req.group.as_ref());
        // Whoever read it last, when this turn doesn't say.
        let (friend, group) = self.steering.readers(session);
        proprioception::now_board::View {
            arc,
            copies: self.copies(),
            bundle_root: self.bundle().root(),
            steering: &self.steering,
            session,
            friend_id,
            whole: req.trust == Trust::Family
                && req.group.as_ref().is_none_or(|g| self.all_family(g)),
            shown: proprioception::shown::Shown::to(
                arc,
                self.bundle().root(),
                session,
                friend.as_deref(),
                group.as_ref(),
                self.clock.now_ms(),
            ),
            hours: self.bundle().agent.context.now_board_hours,
            no_calls: proprioception::now_board::no_calls(&self.sense_host),
        }
    }

    /// What was said before that this turn may be shown, `friend` being who asked and `whole` as in
    /// its view.
    fn applies(
        &self,
        req: &TurnRequest,
        whole: bool,
        friend: Option<&str>,
        arc: &ArcStore,
    ) -> Option<Arc<Applies>> {
        if req.trust.is_guest() {
            return None;
        }
        let root = self.bundle().root();
        let audience = if let Some(id) = heart::hand_off::job_in(&req.session) {
            // A task's turn doesn't say who asked for it or where it reports. Its records do.
            let job = heart::hand_off::of(arc, id);
            let task = arc.get_record(ouro_arc::KIND_SCHEDULED_TASKS, id).ok()?;
            let task = task.map(|task| task.body).unwrap_or_default();
            let to = job.as_ref().and_then(|job| job.answer_to.clone());
            let reports = [
                (&task["target_sense"], &task["target_conversation_id"]),
                to.as_ref().map_or((&Value::Null, &Value::Null), |to| {
                    (&to["sense"], &to["conversation_id"])
                }),
            ];
            // Whoever reads a chat it wasn't asked for in isn't who its remarks were said to.
            let elsewhere = |chat: &str| {
                reports.iter().any(|(sense, to)| {
                    (sense.as_str().zip(to.as_str()))
                        .is_some_and(|(sense, to)| chat != format!("{sense}:{to}"))
                })
            };
            match job.and_then(|job| job.origin) {
                Some(ouro_arc::HabitOrigin::Requested { chat, .. }) if elsewhere(&chat) => None,
                Some(origin) => Audience::of_run(arc, root, &origin),
                None => {
                    let source = arc.record_source(ouro_arc::KIND_SCHEDULED_TASKS, id).ok()?;
                    let ouro_arc::Place::Chat(chat) = source.place else {
                        return None;
                    };
                    if elsewhere(&chat) {
                        return None;
                    }
                    Audience::in_chat(arc, root, &source.said_by?, &chat)
                }
            }
        } else if let Some(id) = req.session.strip_prefix("habit:") {
            Audience::of_habit(arc, root, whole, id, req.habit_origin.as_ref())
        } else if req.group.is_some() {
            Audience::in_chat(arc, root, friend?, &req.session)
        } else {
            Audience::one(friend?)
        }?;
        Some(Arc::new(Applies::new(
            self.bundle().root().to_path_buf(),
            audience,
            &req.session,
            Arc::clone(&self.redactor),
            Arc::clone(&self.clock),
            self.telemetry_sink(),
        )))
    }

    /// What the running turn `req` hears of its own cost.
    fn own_cost<'a>(&'a self, req: &'a TurnRequest, arc: &'a ArcStore) -> costs::OwnCost<'a> {
        let for_owner = !req.trust.is_guest()
            && !heart::fresh_look::looks_in(&req.session)
            && req.group.as_ref().is_none_or(|g| self.all_family(g));
        costs::OwnCost::of_turn(arc, self.clock.as_ref(), &req.session, for_owner)
    }

    /// Whether `group` names who is in it and all of them are Family.
    fn all_family(&self, group: &ouro_sense_host::identity::GroupChat) -> bool {
        use ouro_sense_host::friends::FriendDirectory;
        let friends = ouro_sense_host::friends::BundleFriends::new(self.bundle().root()).records();
        !group.participants.is_empty()
            && group.participants.iter().all(|p| {
                p.friend.as_ref().is_some_and(|(_, id)| {
                    friends
                        .iter()
                        .any(|f| f.id == *id && f.trust_level == Trust::Family)
                })
            })
    }

    /// What the agent's other sessions said since the running turn `req` last looked. A sub-agent
    /// works on its parent's task; the parent's turn hears it.
    fn news(&self, req: &TurnRequest, arc: &ArcStore) -> Option<String> {
        if req.transport.as_deref() == Some("subagent") {
            return None;
        }
        self.view(req, arc, &req.session)
            .for_board(req)
            .news(self.clock.now_ms())
            .map(|text| self.redactor.redact(&text))
    }

    /// friends' picture of the room this turn happened in, when the bundle runs a `friends` server.
    fn social_picture(&self, req: &TurnRequest, who: &who_wrote::Who) -> Option<Vec<Piece>> {
        let (result, asked_ms) = who.picture.as_ref()?;
        let room = friends_living::room_of(req)?;
        let reply = req.reply_to.as_ref()?;
        let transport = req.transport.as_deref().unwrap_or(&reply.sense);
        let arc = self.arc_store().ok();
        // With no answer from the records, any message may be the refused one.
        let refused = arc
            .and_then(|arc| arc.last_refusal(transport, &reply.conversation_id).ok())
            .unwrap_or(Some(*asked_ms));
        friends_living::picture(result, &room, refused, *asked_ms)
    }

    /// Tells friends what the person said in a sense turn's room, one event for each message.
    pub fn observe_said(&self, req: &TurnRequest, said: &[ouro_sense_host::host::Said]) {
        let Some(room) = friends_living::room_of(req)
            .filter(|_| self.mcp_tools.has_server(friends_living::FRIENDS_SERVER))
        else {
            return;
        };
        let running = self
            .mcp_tools
            .friends_version(friends_living::FRIENDS_SERVER);
        let last_word = (!friends_living::takes_late(running.as_ref())).then(|| {
            // Asked once, so of all it ever sent there: a message told later may be older.
            self.last_words.in_room(&room, || {
                let chat = &req.reply_to.as_ref()?.conversation_id;
                self.arc_store().ok()?.last_sent(chat, 0).ok()?
            })
        });
        let now_ms = self.clock.now_ms();
        self.observe(friends_living::inbound_observation(
            req,
            said,
            last_word.as_deref(),
            now_ms,
        ));
    }

    /// Tells friends of a message a sense turn just wrote in its room, answering `reply_to`, and
    /// which messages it had `read` when that isn't all of them so far.
    pub fn observe_wrote(
        &self,
        req: &TurnRequest,
        said: &ouro_sense_host::host::Said,
        reply_to: Option<&str>,
        read: Option<&[String]>,
    ) {
        let now_ms = self.clock.now_ms();
        self.observe(friends_living::wrote_observation(
            req, said, reply_to, read, now_ms,
        ));
    }

    /// Tells friends what a sense turn that didn't finish had `delivered` in its room, less what
    /// it was `told` while the turn ran.
    pub fn observe_sent(
        &self,
        req: &TurnRequest,
        delivered: &[Delivered],
        told: &friends_living::ToldSoFar,
    ) {
        let now_ms = self.clock.now_ms();
        self.observe(friends_living::sent_observation(
            req, delivered, told, now_ms,
        ));
    }

    /// Has the sense host's listener tell friends which of the messages the turn answering `key`
    /// `delivered` went to its room, from `wrote` of them on, and moves `wrote` past them. They are
    /// counted as the turn's report counts them, which leaves out as many as friends was told of.
    fn tell_wrote(
        &self,
        req: &TurnRequest,
        key: &str,
        delivered: &[Delivered],
        wrote: &Cell<usize>,
        earlier: bool,
    ) -> Option<std::sync::mpsc::Receiver<()>> {
        let host = self.sense_host()?;
        let new = friends_living::to_room(req, delivered).skip(wrote.get());
        let new: Vec<_> = new.map(Delivered::said).collect();
        if new.is_empty() {
            return None;
        }
        wrote.set(wrote.get() + new.len());
        host.tell_wrote(key, new, earlier)
    }

    /// Tells friends what the agent delivered in a sense turn's room, less what it was `told`
    /// while the turn ran.
    pub fn observe_answer(
        &self,
        req: &TurnRequest,
        report: &TurnReport,
        told: &friends_living::ToldSoFar,
    ) {
        self.observe(friends_living::outbound_observation(
            req,
            &report.status,
            &report.text,
            &report.delivered,
            report.rest.as_ref(),
            told,
            self.clock.now_ms(),
        ));
    }

    /// Best effort: a friends server that is down or refuses never fails a turn.
    fn observe(&self, args: Option<Value>) {
        if let Some(args) = args {
            let _ = self
                .mcp_tools
                .call(friends_living::FRIENDS_SERVER, "observe", args.clone());
            self.last_words.note(&args, self.clock.now_ms());
        }
    }

    /// For the owner's turns: the chats that have owed an answer for more than ten minutes
    /// ([`ouro_sense_host::host::owed_orientation`]), so the owner's agent knows without
    /// being asked. `None` for anyone else, or when nothing has waited that long.
    fn owed_for_owner(&self, arc: &ArcStore, friend_id: &str) -> Option<String> {
        use ouro_sense_host::friends::FriendDirectory;
        let owner = ouro_sense_host::friends::BundleFriends::new(self.bundle().root()).owner()?;
        if owner.id != friend_id {
            return None;
        }
        let now = self.clock.now_ms();
        let chats = arc
            .owed_inbound(now.saturating_sub(ouro_sense_host::host::OWED_WINDOW_MS))
            .ok()?;
        ouro_sense_host::host::owed_orientation(&chats, now)
    }

    /// When the message a turn answers was sent, or now for one no sense brought. A turn that goes
    /// on after a restart, or that waited its turn, has kept its person waiting since then.
    fn asked_at(&self, req: &TurnRequest) -> u64 {
        let now = self.clock.now_ms();
        let sql = "SELECT json_array(json_extract(payload, '$.params.sent_at'), received_at_ms) \
                   FROM inbound_journal WHERE idempotency_key = ?1";
        let asked = (req.inbound_key.as_deref()).and_then(|key| {
            let arc = self.arc_store().ok()?;
            arc.find_payload(sql, &[ouro_arc::answers(key)]).ok()?
        });
        let times = asked.as_ref().and_then(Value::as_array).into_iter();
        let times = times.flatten().filter_map(Value::as_u64);
        times
            .filter(|at| *at > 0)
            .min()
            .map_or(now, |at| at.min(now))
    }

    /// A turn config with the lane's settings and no system prompt yet.
    fn lane_turn_config(&self, req: &TurnRequest, model: &str) -> TurnConfig {
        let mut cfg = TurnConfig::new(
            &self.bundle().agent.name,
            &req.session,
            req.lane.as_str(),
            model,
        );
        cfg.trust = req.trust;
        cfg.cause = req.inbound_key.as_deref().map(ouro_core::turn::Cause::new);
        let live = self.live_lanes();
        let lane_cfg = live.agent.lane(req.lane).clone();
        cfg.never_stand_in.clone_from(&live.agent.never_stand_in);
        cfg.max_tokens = lane_cfg.max_tokens;
        cfg.effort = lane_cfg.effort;
        cfg.thinking = lane_cfg.thinking.clone();
        cfg
    }

    fn prompt_input(&self, cfg: &TurnConfig) -> ouro_mind::PromptInput<'_> {
        let version = self.versions.latest();
        ouro_mind::PromptInput::new(
            &version.bundle,
            version.instructions(&self.instructions, cfg.trust),
            Vec::new(),
            &[],
            self.budget(cfg),
        )
        .for_trust(cfg.trust)
    }

    /// The work a turn goes on with when it answers an approval: the turn that `asked`, or else the
    /// one `key` answers for, with every other turn that answered for it.
    fn goes_on(
        &self,
        history: &[Message],
        key: &str,
        asked: Option<&str>,
        from: usize,
    ) -> Option<ouro_core::effort::GoesOn> {
        let host = self.sense_host();
        let answered = |key: &str| host.as_ref().and_then(|host| host.answered_for(key));
        let first = answered(asked.unwrap_or(key)).or_else(|| asked.map(str::to_owned))?;
        let mut keys = vec![first];
        for key in history.iter().filter_map(resume::turn_key) {
            if !keys.iter().any(|known| known == key) && answered(key).as_ref() == keys.first() {
                keys.push(key.into());
            }
        }
        Some(ouro_core::effort::GoesOn { keys, from })
    }

    /// The config a conversation turn runs with. Its one system block is cached and the same on
    /// every turn: the psyche, the instructions and the turn-context contract. The turn's
    /// evidence rides on its user message instead ([`attach_turn_context`]), so each turn reuses
    /// the whole cached prefix of the turns before it.
    fn conversation_turn_config(&self, req: &TurnRequest, model: &str) -> TurnConfig {
        let mut cfg = self.lane_turn_config(req, model);
        cfg.hedge_silent_model = ASKED_TWICE_IN.contains(&turn_sense(req));
        cfg.steps_are_messages = steps_are_messages(turn_sense(req));
        cfg.system = ouro_mind::prompt::assemble_cache_friendly(&self.prompt_input(&cfg)).system;
        let arc = match self.arc_store() {
            Ok(arc) => Some(Arc::new(arc)),
            Err(error) => {
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "backup_model_told_unsaved",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("error", error.to_string()),
                );
                None
            }
        };
        let reporting = arc
            .as_ref()
            .and_then(|arc| heart::hand_off::family_report_to(arc, &req.session, req.trust));
        let job = req.session.starts_with("scheduled:") || req.session.starts_with("habit:");
        let family = req.trust == Trust::Family && req.friend_id.is_some() && req.group.is_none();
        let family = if job { reporting.is_some() } else { family };
        if req.reply_to.is_some() {
            cfg.waiting =
                waiting(req, self.asked_at(req)).map(|chat| ouro_core::waiting::Waiting {
                    lets_go_after: chat.lets_go_after.map(|_| self.lets_go_after),
                    stuck_after: chat.stuck_after.map(|_| self.lets_go_after),
                    ..chat
                });
            if let (Some(waiting), Some(chat)) = (&mut cfg.waiting, rest::Chat::of(self, req)) {
                let redactor = Arc::clone(&self.redactor);
                waiting.no_word_yet = Some(ouro_core::waiting::NoWordYet::new(move || {
                    let left = chat.unanswered();
                    left.iter().map(|m| rest::named(m, &redactor)).collect()
                }));
            }
        }
        let pending = req.reply_to.is_some();
        let reply = req
            .inbound_key
            .as_ref()
            .filter(|_| pending)
            .map(|key| format!("out:{key}:1"));
        cfg.on_backup = Some(ouro_core::BackupTeller(Arc::new(
            heart::backup_model::Notice::new(
                self.bundle().root(),
                family,
                self.clock.clone(),
                self.sink.clone(),
                self.credentials.clone(),
            )
            .text_delivery(!job, reply)
            .reporting_to(reporting)
            .with_store(arc),
        )));
        cfg.rest_enabled = true;
        cfg.expects_result = req.expects_result;
        cfg.chat = req.reply_to.as_ref().map(|to| json!({
            "sense": to.sense, "conversation_id": to.conversation_id, "message_id": to.message_id,
        })).or_else(|| {
            let (sense, chat) = req.session.split_once(':')?;
            let (id, thread) = chat.split_once('#').map_or((chat, None), |(id, t)| (id, Some(t)));
            (req.transport.as_deref() == Some(sense) || matches!(sense, "imessage" | "telegram" | "teams"))
                .then(|| json!({"sense":sense,"conversation_id":id,"thread_id":thread}))
        });
        let now = self.clock.now_ms();
        for (section, bytes) in self.prompt_sections(req.trust) {
            self.sink.emit(
                TelemetryEvent::new("daemon", "surface_use", Level::Debug, now)
                    .attr("kind", "prompt")
                    .attr("surface", section)
                    .attr("ok", true)
                    .attr("bytes", bytes as u64)
                    .attr("session_id", req.session.as_str()),
            );
        }
        cfg
    }

    /// The sections of the system prompt a conversation turn of `trust` gets and their sizes in
    /// bytes, as `ax usage` names them: each psyche file it is shown, the instructions, the skills
    /// and the contracts for outside words and turn context.
    pub fn prompt_sections(&self, trust: Trust) -> Vec<(String, usize)> {
        let mut sections: Vec<(String, usize)> = self
            .bundle()
            .psyche_for(trust)
            .map(|f| (format!("psyche/{}", f.name), f.content.len()))
            .collect();
        sections.push((
            "instructions".into(),
            instructions_for(&self.instructions, trust).len(),
        ));
        let listed = &self.versions.latest().prompt.extensions.skills;
        sections.push(("skills".into(), listed.for_prompt().len()));
        sections.push((
            "outside-words".into(),
            ouro_core::outside::OUTSIDE_CONTRACT.len(),
        ));
        sections.push((
            "turn-context".into(),
            ouro_mind::prompt::TURN_CONTEXT_CONTRACT.len(),
        ));
        sections
    }

    /// The config sub-agents start from. A sub-agent's first message is its task, with no
    /// evidence on it, so the turn's `evidence` goes in an uncached second system block. Its
    /// conversation is new, so its instructions list every skill there is now. [`REMARK`] is left
    /// out: it is about a message only the parent sees. It counts its calls
    /// together with `turn`, its parent's: the same call from both is meant twice.
    fn subagent_turn_config(
        &self,
        req: &TurnRequest,
        turn: &TurnConfig,
        evidence: &str,
    ) -> TurnConfig {
        let mut cfg = self.lane_turn_config(req, &turn.model);
        cfg.cause.clone_from(&turn.cause);
        cfg.message.clone_from(&turn.message);
        cfg.remind.clone_from(&turn.remind);
        let instructions = instructions_for(&self.instructions, cfg.trust);
        let now = with_skills(&instructions, &self.extensions().skills);
        let evidence: Vec<&str> = evidence.lines().filter(|line| *line != REMARK).collect();
        let evidence = evidence.join("\n");
        let mut input = self.prompt_input(&cfg);
        input.static_instructions = &now;
        input.volatile_context = Some(&evidence);
        cfg.system = ouro_mind::assemble(&input).system;
        cfg
    }

    /// What `first_look` runs with in the turn for `req`, or `None` where it isn't offered: in a chat
    /// or a call, somebody would wait for it. Like a handed-off job's look, it is shown no board and
    /// no card.
    fn first_look_config(
        &self,
        req: &TurnRequest,
        turn: &TurnConfig,
        now_ms: u64,
    ) -> Option<TurnConfig> {
        let sense = turn_sense(req);
        let offered = heart::fresh_look::offered_in(&req.session)
            && req.trust > Trust::Stranger
            && !HANDS_OFF_IN.contains(&sense)
            && !sense.starts_with("voice")
            && sense != "subagent";
        offered.then(|| {
            let mut bare = TurnRequest::new(&req.session, "");
            (bare.trust, bare.lane) = (req.trust, req.lane);
            bare.friend_id.clone_from(&req.friend_id);
            let evidence = self.volatile_context(&bare, now_ms);
            let mut cfg = self.subagent_turn_config(&bare, turn, &evidence);
            cfg.remind = None;
            cfg
        })
    }

    /// Runs one journaled turn: inbound journal, turn attempt, optional trim, the turn
    /// loop (with full built-in tools + sub-agents), then durable history.
    pub fn run_turn(&self, req: &TurnRequest, model: &dyn ModelExecutor) -> Result<TurnReport> {
        self.run_turn_journaled_inner(req, model, None, None)
    }

    /// Runs one journaled turn while forwarding live assistant text deltas to `on_delta`.
    pub fn run_turn_streaming(
        &self,
        req: &TurnRequest,
        model: &dyn ModelExecutor,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<TurnReport> {
        self.run_turn_journaled_inner(req, model, None, Some(on_delta))
    }

    /// Runs a turn WITHOUT recording an inbound/turn-attempt journal entry — used by
    /// `ouro-sense-host::Host`, which already owns inbound and turn-attempt journaling.
    pub fn run_turn_unjournaled(
        &self,
        req: &TurnRequest,
        model: &dyn ModelExecutor,
        cancel: CancelToken,
    ) -> Result<TurnReport> {
        self.run_turn_unjournaled_inner(req, model, None, cancel, None)
    }

    /// Runs an unjournaled turn while forwarding live assistant text deltas to `on_delta`.
    pub fn run_turn_unjournaled_streaming(
        &self,
        req: &TurnRequest,
        model: &dyn ModelExecutor,
        cancel: CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<TurnReport> {
        self.run_turn_unjournaled_inner(req, model, None, cancel, Some(on_delta))
    }

    /// Runs an unjournaled turn with an `Arc<dyn ModelExecutor>` so in-process sub-agents
    /// spawned from senses share the exact same live provider/failover model.
    pub fn run_turn_unjournaled_arc(
        &self,
        req: &TurnRequest,
        model: Arc<dyn ModelExecutor>,
        cancel: CancelToken,
    ) -> Result<TurnReport> {
        let m_ref = Arc::clone(&model);
        self.run_turn_unjournaled_inner(req, m_ref.as_ref(), Some(model), cancel, None)
    }

    /// Runs an unjournaled turn with an `Arc<dyn ModelExecutor>` while forwarding live assistant
    /// text deltas to `on_delta` (used by `DaemonTurnRunner` for live Teams/iMessage/CLI edits).
    pub fn run_turn_unjournaled_arc_streaming(
        &self,
        req: &TurnRequest,
        model: Arc<dyn ModelExecutor>,
        cancel: CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<TurnReport> {
        let m_ref = Arc::clone(&model);
        self.run_turn_unjournaled_inner(req, m_ref.as_ref(), Some(model), cancel, Some(on_delta))
    }

    fn run_turn_unjournaled_inner(
        &self,
        req: &TurnRequest,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        cancel: CancelToken,
        on_delta: Option<&mut dyn FnMut(&str)>,
    ) -> Result<TurnReport> {
        let _turn = self.begin_turn(req);
        let mut preparation = Preparation::hosted(self, &cancel);
        self.refresh_bundle();
        preparation.next(Phase::Ready);
        self.check_ready()?;
        let canonical = self.canonical_request(req);
        let req: &TurnRequest = &canonical;
        // The sense host checks before claiming an attempt. A standalone ACP
        // daemon has no host, but shares the serving daemon's conversations.
        #[cfg(windows)]
        if !self.serves.load(Ordering::SeqCst) {
            self.admit_foreground(&req.session, Some(&cancel))?;
        }
        preparation.next(Phase::State);
        let (model_name, pinned) = self.pin_turn(req.lane, model)?;
        let model: &dyn ModelExecutor = pinned.as_deref().unwrap_or(model);
        let child_model = pinned.clone().or(child_model);
        let shared = self.ensure_state()?;
        preparation.next(Phase::SessionAdmission);
        if let Some(ref m) = child_model {
            self.adopt_turn_executor(req.lane, m);
        }
        cancel.beat();
        let waits = cancel.alive_while(Alive::WaitingFor("the chat's other turn"));
        let mut session_lock = self.session_lock(&req.session);
        let _guard = loop {
            if let Some(guard) = self.take_session(&session_lock, &req.session) {
                break guard;
            }
            session_lock = self.session_lock(&req.session);
        };
        drop(waits);
        let key = req.inbound_key.clone().unwrap_or_else(|| {
            format!(
                "sense:{}:{}",
                sanitize(&req.session),
                random_hex(&OsRng, 12)
            )
        });
        let result = alone(|| {
            self.attempt(
                req,
                &model_name,
                shared,
                model,
                child_model,
                &key,
                TurnMailbox::Caller(cancel),
                on_delta,
                preparation,
                false,
            )
        })?;
        self.after_turn();
        Ok(result)
    }

    fn run_turn_journaled_inner(
        &self,
        req: &TurnRequest,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        on_delta: Option<&mut dyn FnMut(&str)>,
    ) -> Result<TurnReport> {
        let _turn = self.begin_turn(req);
        let mut preparation = Preparation::new(self);
        self.refresh_bundle();
        preparation.next(Phase::Ready);
        // A caller reconnecting after a refusal needs no working model or credentials.
        if let Some(key) = req.inbound_key.as_deref()
            && let Some(arc) = self.open_arc_readonly()?
            && arc.turn_refused(key)?
        {
            preparation.discard();
            return self.refused_report(&self.canonical_session(&req.session), key);
        }
        self.check_ready()?;
        let canonical = self.canonical_request(req);
        let req: &TurnRequest = &canonical;
        preparation.next(Phase::State);
        let (model_name, pinned) = self.pin_turn(req.lane, model)?;
        let model: &dyn ModelExecutor = pinned.as_deref().unwrap_or(model);
        let child_model = pinned.clone().or(child_model);
        let shared = self.ensure_state()?;
        if let Some(ref m) = child_model {
            self.adopt_turn_executor(req.lane, m);
        }
        self.run_journaled(
            req,
            &model_name,
            shared,
            model,
            child_model,
            None,
            "cli",
            on_delta,
            preparation,
        )
    }

    /// Records `req` with who runs it, runs one attempt and settles it. `held` is the session's
    /// lock when the caller already has it, and `by` is who asked when `req` names no transport.
    #[allow(clippy::too_many_arguments)]
    fn run_journaled(
        &self,
        req: &TurnRequest,
        model_name: &str,
        shared: &Arc<SharedState>,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        held: Option<MutexGuard<'_, ()>>,
        by: &str,
        on_delta: Option<&mut dyn FnMut(&str)>,
        mut preparation: Preparation<'_>,
    ) -> Result<TurnReport> {
        #[cfg(windows)]
        {
            preparation.next(Phase::SessionAdmission);
            self.admit_foreground(&req.session, None)?;
        }
        preparation.next(Phase::Journal);
        let arc = &shared.arc;
        let _unsettled = Unsettled::one_more(&self.unsettled);
        let now = self.clock.now_ms();
        let key = req
            .inbound_key
            .clone()
            .unwrap_or_else(|| format!("{by}:{}:{now}", sanitize(&req.session)));
        let owner = hands::tools::child_registry::owner();
        // The whole request, so the next daemon can run the turn again if this one stops.
        let mut payload = serde_json::to_value(req).map_err(ouro_arc::ArcError::from)?;
        payload["inbound_key"] = json!(key);
        payload["owner"] = owner.clone();
        payload["command"] = json!(!self.serves.load(Ordering::SeqCst));
        arc.record_inbound(
            &InboundEvent {
                transport: turn_sense(req),
                idempotency_key: &key,
                payload: &payload,
            },
            now,
        )?;
        // The scheduler looks before it claims, so that another copy of the agent can run it.
        preparation.next(Phase::ModelWait);
        if held.is_none() && !self.wait_for_model(req.lane, model) {
            return Ok(report(&key, "in_progress", ""));
        }
        // The lane may have been edited while it waited.
        let (model_name, pinned) = match self.pin_turn(req.lane, model) {
            Ok((name, pinned)) => (name, pinned),
            Err(_) => (model_name.to_string(), None),
        };
        // Only its own model knows that it was stopped.
        let pinned = pinned.filter(|_| !model.stopped());
        let model = pinned.as_deref().unwrap_or(model);
        let child_model = pinned.clone().or(child_model);
        preparation.next(Phase::Journal);
        let now = self.clock.now_ms();
        // A turn that won't run again: what it left says whether it waits on a person, and what it
        // sent before it was cut off.
        let ended = |status: &str, text: &str| {
            let mut history = self.load_history(&req.session)?;
            let over = earlier_boot(req.boot_id.as_deref());
            let mut status = status;
            let mut text = text;
            match resume::find(arc, req, &key, &mut history, &|_| true)? {
                Found::Approval(cp) if !over || !drop_approval(arc, &cp)? => {
                    return Ok(self.render(&key, TurnOutcome::AwaitingApproval(cp), 0));
                }
                // Its question is withdrawn, now or by an earlier look: that leaves its call without a result.
                Found::Approval(_) | Found::Steps { added: Some(_), .. } if over => {
                    (status, text) = ("cancelled", "");
                }
                _ => {}
            }
            let mut ended = report(&key, status, text);
            ended.delivered = resume::delivered(&history, &key);
            Ok(ended)
        };
        let attempt = match arc.begin_turn(&key, MAX_TURN_ATTEMPTS, now)? {
            TurnStart::Started { .. }
                if earlier_boot(req.boot_id.as_deref()) && !self.has_reply(arc, req, &key)? =>
            {
                preparation.discard();
                arc.complete_turn_early(&key, &ended_with_boot())?;
                return ended("cancelled", "");
            }
            TurnStart::Started { attempt } => attempt,
            TurnStart::AlreadyRunning => {
                preparation.discard();
                return Ok(report(&key, "in_progress", ""));
            }
            TurnStart::AlreadyCompleted => {
                preparation.discard();
                if arc.joined_turn(&key)?.is_some() {
                    let end = self.turn_end(req)?;
                    return Ok(end.unwrap_or_else(|| report(&key, "in_progress", "")));
                }
                if arc.turn_refused(&key)? {
                    return self.refused_report(&req.session, &key);
                }
                // A task is settled by how its run ended, also when the daemon stopped in between.
                if let Some(early) = arc.ended_early(&key)? {
                    let said = |name: &str| early[name].as_str().unwrap_or_default();
                    return ended(said("status"), said("text"));
                }
                return ended(
                    "duplicate",
                    "already handled; the model was not called again",
                );
            }
            TurnStart::Exhausted { attempts } => {
                preparation.discard();
                let why = arc.turn_attempt(&key)?.and_then(|t| t.last_error);
                let why = why.map(|why| format!(": {why}")).unwrap_or_default();
                return ended(
                    "abandoned",
                    &format!("gave up after {attempts} attempts{why}"),
                );
            }
        };
        preparation.next(Phase::SessionAdmission);
        // Another process may have recorded it first.
        arc.set_turn_owner(&key, &owner)?;
        let mut session_lock = self.session_lock(&req.session);
        let _guard = match held {
            Some(guard) => guard,
            None => loop {
                if let Some(guard) = self.take_session(&session_lock, &req.session) {
                    break guard;
                }
                session_lock = self.session_lock(&req.session);
            },
        };
        // The turn it waited behind may have answered it, when it said the same.
        if arc.joined_turn(&key)?.is_some() {
            preparation.discard();
            let end = self.turn_end(req)?;
            return Ok(end.unwrap_or_else(|| report(&key, "in_progress", "")));
        }
        let with_them = self.with_those_that_waited(&key)?;
        let req = with_them.as_ref().unwrap_or(req);
        let ran = alone(|| {
            self.attempt(
                req,
                &model_name,
                shared,
                model,
                child_model,
                &key,
                TurnMailbox::own(req, by, Some(attempt)),
                on_delta,
                preparation,
                true,
            )
        });
        match ran {
            Ok(r) if r.status == "in_progress" => {
                arc.defer_waiting_turn(&key, attempt)?;
                Ok(r)
            }
            Ok(r) if r.status == "refused" => Ok(r),
            Ok(r) => {
                self.list_answer(arc, &key, &req.session, &r.said);
                if r.status == "cancelled" {
                    arc.note_turn_error(&key, imessage_health::STOPPED_ON_REQUEST)?;
                }
                let early = heart::scheduler::is_occurrence(&key)
                    && heart::scheduler::stopped_early(&r.status);
                #[cfg(test)]
                run_test_before_turn_completion(&key);
                let complete = || {
                    if early {
                        let text = self.redactor.redact(&r.text);
                        arc.complete_turn_early(&key, &json!({"status": r.status, "text": text}))
                    } else {
                        arc.complete_turn(&key)
                    }
                };
                match complete() {
                    Ok(()) => {}
                    Err(error) if heart::scheduler::is_occurrence(&key) && error.is_busy() => {
                        if let Err(retry) = complete() {
                            if !retry.is_busy() {
                                return Err(retry.into());
                            }
                            self.sink.emit(
                                TelemetryEvent::new(
                                    "daemon",
                                    "turn_completion_busy",
                                    Level::Warn,
                                    self.clock.now_ms(),
                                )
                                .attr("inbound_key", key.as_str())
                                .attr("error", retry.to_string()),
                            );
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
                // The journal also closes cancelled and timed-out attempts. Only an
                // actual answer (including rest) settles a fleet warning for other copies.
                if req.session == "mcp:local:doctor"
                    && r.status == "completed"
                    && (key.starts_with("doctor:") || key.starts_with("doctor-gap:"))
                    && let Err(error) =
                        senses::peers::fleet_finished(self.bundle().root(), arc, &key)
                {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "peer_warnings_unrecorded",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("error", error.to_string()),
                    );
                }
                self.after_turn();
                Ok(r)
            }
            Err(e) => {
                // It failed or was stopped, but what it said in the steps it finished got there.
                if let Ok(history) = self.load_history(&req.session) {
                    let said = resume::said(&history, &key, history.len());
                    self.list_answer(arc, &key, &req.session, &said);
                }
                if matches!(&e, DaemonError::HistoryBusy { .. })
                    && heart::scheduler::is_occurrence(&key)
                {
                    if let Err(busy) = arc.defer_waiting_turn(&key, attempt) {
                        if !busy.is_busy() {
                            return Err(busy.into());
                        }
                        arc.defer_waiting_turn(&key, attempt)?;
                    }
                    return Err(e);
                }
                // The scheduler tries again as another occurrence, never under this key.
                let once = heart::scheduler::is_occurrence(&key);
                let attempts = if once { 0 } else { MAX_TURN_ATTEMPTS };
                let why = match &e {
                    DaemonError::Turn(TurnError::Model(ModelError::Cancelled)) => {
                        imessage_health::STOPPED_ON_REQUEST.to_string()
                    }
                    _ => e.to_string(),
                };
                arc.fail_turn(&key, &why, attempts)?;
                Err(e)
            }
        }
    }

    fn refused_report(&self, session: &str, key: &str) -> Result<TurnReport> {
        let mut result = report(key, "refused", REFUSAL_REPLY);
        let reader = self.arc_store()?.joined_turn(key)?;
        result.delivered = resume::delivered(
            &self.load_history(session)?,
            reader.as_deref().unwrap_or(key),
        );
        Ok(result)
    }

    fn settle_refusal(
        &self,
        req: &TurnRequest,
        key: &str,
        reason: &ouro_core::Refusal,
        history: &[Message],
        listing: Option<&mut OwnTurnListing<'_>>,
        settled_at_retirement: bool,
    ) -> Result<TurnReport> {
        let Some(listing) = listing else {
            // The host settles a sense turn, its mailbox and absorbed messages together.
            return Err(TurnError::Model(ModelError::Refused(reason.clone())).into());
        };
        let (missed, notes) = listing.close();
        let arc = self.arc_store()?;
        let now = self.clock.now_ms();
        let unsaved = |e: ouro_arc::ArcError| {
            TurnError::RefusalRetirement(ApprovalError::Store(e.to_string()))
        };
        if !settled_at_retirement && req.session.starts_with("scheduled:") {
            heart::asks::keep_refusal_notes(&arc, key, &notes).map_err(unsaved)?;
        }
        if settled_at_retirement {
            // Only guidance that arrived between the retirement snapshot and
            // mailbox closure can still need recording. Never queue a second wake.
            if missed > 0 && arc.turn_origin(key)?.is_some() {
                arc.refuse_turn(key, reason, None, &[], &notes, now)?;
            }
            self.mark_snapshots_dirty();
        } else if let Some(origin) = arc.turn_origin(key).map_err(unsaved)? {
            let mut notice = self.direct_notice(&arc, req, key, origin)?;
            if missed > 0
                && let Some(task) = &mut notice
            {
                task.prompt
                    .push_str(&format!(" Unread guidance: {missed}."));
            }
            arc.refuse_turn(key, reason, notice.as_ref(), &[], &notes, now)
                .map_err(unsaved)?;
            self.mark_snapshots_dirty();
        }
        // Only after the journal hides the refused span can the drain tell which
        // delivered sends need a standalone record. The session is still locked.
        self.drain_outbound_records(&req.session);
        // A scheduled turn's text is kept in its receipt, and its news has the reasons already.
        let text = match matches!(turn_sense(req), "scheduler" | "habit") {
            true => REFUSAL_REPLY.to_string(),
            false => {
                (self.redactor).redact(&ouro_sense_host::runner::refusal_reply(reason.asked()))
            }
        };
        let mut result = report(key, "refused", &text);
        result.refusal_code = ModelError::refusal_category(reason).map(str::to_owned);
        result.delivered = resume::delivered(history, key);
        result.undelivered_guidance = missed;
        Ok(result)
    }

    fn direct_notice(
        &self,
        arc: &ArcStore,
        req: &TurnRequest,
        key: &str,
        (sense, friend_id, trust): (String, Option<String>, Trust),
    ) -> Result<Option<ouro_arc::ScheduledTask>> {
        use ouro_sense_host::friends::{BundleFriends, FriendDirectory};
        if matches!(sense.as_str(), "scheduler" | "habit" | "subagent")
            || req.session == waiting::DOCTOR
        {
            return Ok(None);
        }
        let sender = friend_id.and_then(|id| {
            BundleFriends::new(self.bundle().root())
                .records()
                .into_iter()
                .find(|f| f.id == id && !f.revoked())
        });
        Ok(Some(refusal_notice(
            arc,
            key,
            &sense,
            sender.as_ref().map(|f| (f.name.as_str(), f.id.as_str())),
            trust.min(req.trust),
            &self.redactor,
            self.clock.now_ms(),
        )?))
    }

    /// How the turn `req` asked for under its key ended, read from what the daemon saved and
    /// without running anything: its reply or approval, `abandoned` with why when it left neither,
    /// or `None` while it runs or waits to go on after a restart. A turn nobody recorded is
    /// `not_recorded`. A message another turn read ended as that turn did.
    pub fn turn_end(&self, req: &TurnRequest) -> Result<Option<TurnReport>> {
        let req = self.canonical_request(req);
        let key = req.inbound_key.as_deref().unwrap_or_default();
        let arc = self.arc_store()?;
        // Its own turn first: the write that ends a joined message also says which turn read it.
        let mut by = key.to_string();
        let mut turn = arc.poll_turn_attempt(key)?;
        if turn.as_ref().is_some_and(|turn| !turn.is_in_progress())
            && let Some(reader) = arc.joined_turn(key)?
        {
            turn = arc.poll_turn_attempt(&reader)?;
            by = reader;
        }
        let Some(turn) = turn else {
            return Ok(Some(report(key, "not_recorded", "")));
        };
        if turn.is_in_progress() {
            return Ok(None);
        }
        if arc.turn_refused(&by)? {
            return self.refused_report(&req.session, key).map(Some);
        }
        // One that was stopped is completed, with why.
        if let Some(why) = turn.last_error {
            return Ok(Some(report(key, "abandoned", &why)));
        }
        let mut history = self.load_history(&req.session)?;
        let mut ended = match resume::find(&arc, &req, &by, &mut history, &|_| true)? {
            Found::Approval(cp) => self.render(key, TurnOutcome::AwaitingApproval(cp), 0),
            Found::Reply(text) => report(key, "completed", &text),
            _ => report(key, "abandoned", "the turn ended without a saved reply"),
        };
        ended.delivered = resume::delivered(&history, &by);
        Ok(Some(ended))
    }

    fn check_ready(&self) -> Result<()> {
        if self.bundle().has_errors() {
            return Err(DaemonError::BundleNotReady(
                self.bundle()
                    .diagnostics()
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .cloned()
                    .collect(),
            ));
        }
        Ok(())
    }

    fn check_ready_for_scheduled_lane(&self, lane: LaneName) -> Result<()> {
        let blocking: Vec<Diagnostic> = self
            .bundle()
            .diagnostics()
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .filter(|d| {
                // Allow scheduled runs falling back to `outward` when only `inner` is unconfigured.
                !(lane == LaneName::Outward
                    && matches!(d.code.as_str(), "lane_missing" | "provider_model_missing")
                    && d.message.contains("`inner`"))
            })
            .cloned()
            .collect();
        if !blocking.is_empty() {
            return Err(DaemonError::BundleNotReady(blocking));
        }
        Ok(())
    }

    /// Non-blocking scheduled turn runner used by [`BackgroundScheduler`] and `run_habit_now`.
    /// Returns `Ok(None)` immediately if `req.session` is currently held by another active turn,
    /// here or in a process that may still live, such as the daemon this one replaces.
    pub fn try_run_scheduled_turn_arc(
        &self,
        req: &TurnRequest,
        model: Arc<dyn ModelExecutor>,
    ) -> Result<Option<TurnReport>> {
        let _turn = self.begin_turn(req);
        let mut preparation = Preparation::new(self);
        self.refresh_bundle();
        preparation.next(Phase::Ready);
        self.check_ready_for_scheduled_lane(req.lane)?;
        let mut canonical = self.canonical_request(req);
        let req: &TurnRequest = &canonical;
        preparation.next(Phase::State);
        let (model_name, pinned) = self.pin_turn(req.lane, model.as_ref())?;
        let model = pinned.unwrap_or(model);
        let shared = self.ensure_state()?;
        preparation.next(Phase::SessionAdmission);
        let session_lock = self.session_lock(&req.session);
        let Ok(guard) = session_lock.try_lock() else {
            preparation.discard();
            return Ok(None);
        };
        if self.is_session_in_doubt(&req.session) {
            preparation.discard();
            return Ok(None);
        }
        let _takeover = self
            .copies()
            .and_then(|copies| copies.taking_over(canonical.to_mut()));
        let req: &TurnRequest = &canonical;
        self.adopt_turn_executor(req.lane, &model);
        let m_ref = Arc::clone(&model);
        self.run_journaled(
            req,
            &model_name,
            shared,
            m_ref.as_ref(),
            Some(model),
            Some(guard),
            "scheduler",
            None,
            preparation,
        )
        .map(|report| Some(report).filter(|r| r.status != "in_progress"))
    }

    fn read_notes(&self, req: &TurnRequest) -> Option<heart::copies::NotesAhead> {
        // Somebody who takes a fresh look isn't told of other chats.
        let copies = (self.copies.get()).filter(|_| !heart::fresh_look::looks_in(&req.session));
        copies.map(|copies| copies.read_ahead(req))
    }

    fn notes_at_last(
        &self,
        req: &TurnRequest,
        notes: heart::copies::NotesAhead,
        cancel: &CancelToken,
    ) -> Option<NotesRead> {
        match self.copies.get() {
            Some(copies) => copies.notes_at_last(req, notes, cancel),
            None => notes.wait(cancel),
        }
    }

    /// What was said in the chat of `req` on the agent's other copies, and whether any of it may
    /// be missing. `spent` is from [`Self::read_notes`].
    /// With `whole`, when only Family reads the chat, also which cards changed there.
    fn quotes(
        &self,
        req: &TurnRequest,
        history: &[Message],
        whole: bool,
        spent: &mut NotesRead,
    ) -> Option<String> {
        let copies = self.copies()?;
        let mut missed = false;
        let words = copies.conversation(req, history, whole, &mut missed, spent);
        let cards = whole.then(|| copies.cards_elsewhere(missed)).flatten();
        let words: Vec<_> = words.into_iter().chain(cards).collect();
        (!words.is_empty()).then(|| self.redactor.redact(&words.join("\n")))
    }

    fn build_user_message(&self, req: &TurnRequest) -> Message {
        if req.media.is_empty() {
            return Message::user_text(&req.message);
        }
        let mut blocks = Vec::new();
        if !req.message.is_empty() {
            blocks.push(ContentBlock::text(&req.message));
        }
        for item in req.media.iter().filter(|item| item.vlm_safe) {
            match item.block() {
                Ok(block) => blocks.push(block),
                Err(reason) => {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "staged_media_skipped",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("handle", item.handle.as_str())
                        .attr("mime", item.mime.as_str())
                        .attr("reason", reason),
                    );
                }
            }
        }
        if blocks.is_empty() {
            Message::user_text(&req.message)
        } else {
            Message::user(blocks)
        }
    }

    fn send_line(
        &self,
        req: &TurnRequest,
        shared: &SharedState,
        send: &ouro_arc::Moment,
    ) -> Result<SendLine> {
        let at = format_utc_iso8601(send.at_ms);
        let clean = |s: &str| neutralize_turn_context_tags(&self.redactor.redact(s)).into_owned();
        // A file's name, why a part failed and the sending session aren't a guest's.
        let (from, said) = if req.trust.is_guest() {
            let (record, stored) = shared.arc.get_side_effect_and_payload(&send.key)?;
            let receipt = record.and_then(|r| r.receipt).unwrap_or(Value::Null);
            let said = stored
                .map(|s| said_in(&s.payload, &receipt))
                .unwrap_or_default();
            let doubted = send.kind == ouro_arc::MomentKind::Unconfirmed;
            let parts = doubted.then(|| parts_in(&send.text)).flatten();
            (String::new(), parts.unwrap_or_default() + &said)
        } else {
            let from = proprioception::now_board::sender_of(&send.key).unwrap_or("the harness");
            (format!(" from {from}"), send.text.clone())
        };
        let sense = send_sense(send);
        let attempt = clean(&format!("[Outgoing {sense}{from} at {at}: "));
        let header = format!("{attempt}{}]", clean(&imessage_status(send)));
        let words = clean(&said);
        Ok(SendLine {
            attempt,
            header,
            words,
        })
    }

    /// Each of `sends` with whether it is old and a turn here was told how it stands. A cut takes
    /// that turn's opening out of the history, so the first turn to find it there notes it, for
    /// turns that are sent the chat at the same trust.
    fn with_told(
        &self,
        req: &TurnRequest,
        shared: &SharedState,
        sends: Vec<ouro_arc::Moment>,
        history: &[Message],
        history_trust: Trust,
    ) -> Result<Vec<(ouro_arc::Moment, bool)>> {
        let now = self.clock.now_ms();
        let prefix = format!("send-told:{}:{history_trust:?}:", req.session);
        let noted: BTreeSet<String> = shared.arc.flags_with(&prefix)?.into_iter().collect();
        // A turn can save its opening and end before a model reads it, so only an answer of its own
        // shows that one did.
        let (mut read, mut opening) = (Vec::new(), None);
        for message in history.iter().filter(|m| m.removed.is_none()) {
            if turn_context_of(message).is_some() {
                opening = Some(message);
            } else if message.role == Role::Assistant && !message.proactive_outbound {
                read.extend(opening.take().cloned());
            }
        }
        let heard = evidence_sent(req, history_trust, &read);
        // A guest or a clean turn isn't told again how a send ended that another turn heard of.
        let by_any: Vec<&str> = read.iter().filter_map(turn_context_of).collect();
        let told = |send: &ouro_arc::Moment| -> Result<bool> {
            let doubted = send.kind == ouro_arc::MomentKind::Unconfirmed;
            // Only Family's turns can read the chat's sends, so no other is left with a count.
            if now.saturating_sub(send.at_ms) <= SETTLED_NEWS_MS
                || doubted && req.trust != Trust::Family
            {
                return Ok(false);
            }
            let note = format!("{prefix}{:?}:{}", send.kind, send.key);
            if noted.contains(&note) {
                return Ok(true);
            }
            let noting = if doubted {
                let line = self.send_line(req, shared, send)?;
                line.seen(&heard, &line.header)
            } else {
                verdict_on_record(&heard, send, &self.redactor)
            };
            if noting {
                shared.arc.set_flag(&note, true, now)?;
            }
            Ok(noting || !doubted && verdict_on_record(&by_any, send, &self.redactor))
        };
        (sends.into_iter())
            .map(|send| told(&send).map(|told| (send, told)))
            .collect()
    }

    /// What a turn sent `history` still has to hear of `sends`, each as [`Self::with_told`] gives
    /// it.
    fn imessage_news(
        &self,
        req: &TurnRequest,
        shared: &SharedState,
        sends: &[(ouro_arc::Moment, bool)],
        history: &[Message],
        history_trust: Trust,
    ) -> Result<String> {
        let told = evidence_sent(req, history_trust, history);
        let (mut news, mut counted) = (String::new(), Vec::new());
        for (send, told_before) in sends.iter().rev() {
            let settled = send.kind != ouro_arc::MomentKind::Unconfirmed;
            let line = self.send_line(req, shared, send)?;
            if settled && line.seen(&told, &line.attempt) {
                // The earlier turn already holds the actual words. Only add
                // the change of verdict, not another copy of the message.
                if !told.iter().any(|text| text.contains(&line.header)) {
                    push_line(&mut news, &line.header);
                }
            } else if !line.seen(&told, &line.header) {
                match told_before {
                    false => push_line(&mut news, &format!("{} {}", line.header, line.words)),
                    true if !settled => counted.push(send),
                    true => {}
                }
            }
        }
        if let Some(line) = doubts_counted(&counted)
            && !told.iter().any(|text| text.contains(&line))
        {
            push_line(&mut news, &line);
        }
        Ok(news)
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt(
        &self,
        req: &TurnRequest,
        model_name: &str,
        shared: &Arc<SharedState>,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        key: &str,
        mailbox: TurnMailbox,
        on_delta: Option<&mut dyn FnMut(&str)>,
        mut preparation: Preparation<'_>,
        show_failed: bool,
    ) -> Result<TurnReport> {
        preparation.next(Phase::History);
        if shared.arc.turn_refused(key)? {
            preparation.discard();
            return self.refused_report(&req.session, key);
        }
        let copies = self.copies.get().cloned();
        let waiter = Waiter {
            arc: (*shared.arc).clone(),
            key: key.into(),
            copies: copies.filter(|_| heart::scheduler::is_occurrence(key)),
            began_ms: self.clock.now_ms(),
        };
        // Read beside the rest, and begun only now, so they are newer than what the person wrote.
        let mut notes = self.read_notes(req);
        let waits = WaitsForSignIn::new(model, model_name, req.lane, self.sign_ins(), Some(waiter));
        let model: &dyn ModelExecutor = &waits;
        let child_model = self.child_waits(child_model, model_name, req.lane);
        let summarizes = child_model.clone().filter(|_| !req.clean_context);
        self.drain_outbound_records(&req.session);
        let read_ms = self.clock.now_ms();
        let loaded = self.load_history_with_generation(&req.session)?;
        let mut history = loaded.messages;
        let history_gen = Cell::new(loaded.generation);
        mailbox.beat();
        // All callers (including scheduled and sense turns) have claimed this turn
        // before reaching here. Do not save an invented unknown result while the
        // actual attempt is still being reconciled.
        for send in resume::interrupted_sends(&shared.arc, req, &history)? {
            if shared
                .arc
                .get_side_effect(&send)?
                .is_some_and(|row| row.status == ouro_arc::SideEffectStatus::Attempted)
            {
                let Some(host) = self.sense_host() else {
                    return Ok(report(key, "in_progress", ""));
                };
                let _waits = match &mailbox {
                    TurnMailbox::Caller(cancel) => {
                        Some(cancel.alive_while(Alive::WaitingFor("word of what became of a text")))
                    }
                    TurnMailbox::Own { .. } => None,
                };
                preparation.next(Phase::EarlierSend);
                if !host.wait_for_imessage_recovery(&send, &self.stopping)? {
                    return Ok(report(key, "in_progress", ""));
                }
                notes = self.read_notes(req);
                preparation.next(Phase::History);
            }
        }
        preparation.next(Phase::Command);
        // A turn can end before it gets here, and what it left shouldn't run beside this one.
        self.end_unwanted_commands(&shared.arc);
        let (mut mailbox, mut listed) = (mailbox, None);
        let left = self.left_commands(key);
        if !left.is_empty() {
            // Opened early, so the turn can be stopped while it waits.
            let (cancel, listing) = self.open_mailbox(req, Some(key), mailbox);
            // Now already, so that one they had wait stands still over a restart too.
            self.stands_still_when_told(&shared.arc, &req.session, &cancel);
            self.wait_for_commands(req, shared, key, &history, &left, &cancel)?;
            notes = self.read_notes(req);
            mailbox = TurnMailbox::Caller(cancel.clone());
            listed = Some((cancel, listing));
        }
        preparation.next(Phase::History);
        let _apart = self.commands_apart.of_turn(&req.session, key);
        // The results a restart just added are in no saved history yet.
        let mut unsaved = None;
        let tools = OnceLock::new();
        let is_read = |tool: &str| {
            let tools = tools.get_or_init(|| self.live_tools(shared).descriptors());
            hands::tools::only_reads(tools, tool)
        };
        let cut_off = match resume::find(&shared.arc, req, key, &mut history, &is_read)? {
            Found::Nothing => {
                if let Err(error) = shared.arc.note_turn_runs(key, crate::ENGINE_VERSION) {
                    // Only what a turn hears of an upgrade in its first step depends on it.
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "turn_version_not_noted",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("inbound_key", key)
                        .attr("error", error.to_string()),
                    );
                }
                None
            }
            Found::Steps { start, ask, added } => {
                unsaved = added;
                Some((start, ask))
            }
            Found::Reply(text) => {
                // An earlier attempt ran them on a token of its own.
                if let TurnMailbox::Caller(cancel) = &mailbox {
                    let tools = receipts::ran(resume::own(&history, key));
                    self.steering.note_ran(&req.session, cancel, tools);
                }
                // The answer is in the saved history already.
                match self.save_history_cas(&req.session, &history, loaded.generation, None) {
                    Err(error @ DaemonError::HistorySaveBusy { .. })
                        if heart::scheduler::is_occurrence(key) =>
                    {
                        self.final_save_failed(&req.session, &error);
                    }
                    saved => {
                        saved?;
                    }
                }
                preparation.discard();
                let mut done = report(key, "completed", &text);
                done.delivered = resume::delivered(&history, key);
                done.said = resume::said(&history, key, history.len());
                return Ok(done);
            }
            Found::Approval(checkpoint) => {
                preparation.discard();
                if show_failed {
                    shared.arc.hold_failed_turns(key, &checkpoint.id)?;
                }
                let steps = resume::with_cut_step(&history, &checkpoint);
                let mut waits = self.render(key, TurnOutcome::AwaitingApproval(checkpoint), 0);
                waits.delivered = resume::delivered(&steps, key);
                waits.said = resume::said(&history, key, history.len());
                return Ok(waits);
            }
        };
        if show_failed {
            shared.arc.note_failed_turns(key, &[])?;
        }
        let private_notice = req.transport.as_deref() == Some("scheduler")
            && req.session.starts_with("scheduled:refusal-");
        // A first look knows only what its prompt says, so it can find what the agent can't see.
        let first_look = heart::fresh_look::looks_in(&req.session);
        let apart = private_notice || first_look;
        // Another turn may have sent something in this chat between two attempts of this one.
        let sent_in = |turn: &[Message]| resume::delivered(turn, key);
        // Friends hears what an earlier attempt wrote before it is asked who is owed an answer.
        let wrote = Cell::new(0);
        if let Some((start, _)) = &cut_off
            && let Some(told) =
                self.tell_wrote(req, key, &sent_in(&history[*start..]), &wrote, true)
        {
            preparation.next(Phase::Friends);
            let _ = told.recv();
            notes = self.read_notes(req);
        }
        // Beside the notes, and only now that friends has heard what an earlier attempt wrote.
        let who = (!apart).then(|| who_wrote::Lookup::of(self, req).ahead());
        // Asked first, so most of its wait passes while the turn is made ready.
        let asked = (cut_off.is_none())
            .then(|| self.ask_the_room(&history, req))
            .flatten();
        // A send the caller couldn't confirm has no "you sent" record. Its sense is asked about it
        // while the notes are read. But a sense answers about one chat in turn, so a look at the
        // chat itself goes first.
        let sends_here = req.session.starts_with("imessage:") || req.session.starts_with("a2a:");
        let looks = (self.copies.get()).is_some_and(|copies| copies.looks_at_chat(req));
        let check_sends = || {
            let host = self.sense_host().filter(|_| sends_here);
            host.map(|host| host.check_sends_soon(&req.session, ouro_sandbox::alike()))
                .transpose()
        };
        if !looks {
            preparation.next(Phase::UnconfirmedSends);
            check_sends()?;
        }
        preparation.next(Phase::Notes);
        // Before the rest of the evidence, which tells what they hold too.
        if let Some(notes) = notes {
            let Some(read) = self.notes_at_last(req, notes, mailbox.cancel_token()) else {
                return Ok(report(key, "cancelled", ""));
            };
            *preparation.notes_read() = read;
        }
        let whole = self
            .view(req, &shared.arc, &req.session)
            .for_board(req)
            .whole;
        let quotes = (!first_look)
            .then(|| self.quotes(req, &history, whole, preparation.notes_read()))
            .flatten();
        let mut can_wait = CanWait::default();
        mailbox.beat();
        preparation.next(Phase::UnconfirmedSends);
        if looks {
            check_sends()?;
        }
        // Read only now, because word of one can have come since its sense was asked.
        let sends = sends_here
            .then(|| shared.arc.checked_sends(&req.session))
            .transpose()?;
        preparation.next(Phase::Evidence);
        let shown_ms = self.clock.now_ms();
        let mut evidence = if apart {
            self.volatile_context(req, shown_ms)
        } else {
            self.turn_evidence(
                req,
                shown_ms,
                who,
                preparation.evidence_parts(),
                &mut can_wait,
            )
        };
        mailbox.beat();
        // The trust the stored history is read at, for what the model is sent and what it was told.
        let history_trust = self
            .view(req, &shared.arc, &req.session)
            .for_board(req)
            .history_trust(req.trust);
        // Judged by the whole chat, before a trim leaves any of it out.
        let imessage_sends = sends
            .map(|sends| self.with_told(req, shared, sends, &history, history_trust))
            .transpose()?;
        let view = self.view(req, &shared.arc, &req.session);
        let now_ms = self.clock.now_ms();
        // The board and the topic lookup share one reading of the desk for the whole turn.
        preparation.next(Phase::Desk);
        let desk = (!apart && req.transport.as_deref() != Some("subagent"))
            .then(|| Desk::seen_by(&view, now_ms, &self.shelf))
            .flatten();
        mailbox.beat();
        preparation.next(Phase::Board);
        let view = view.for_board(req);
        if !private_notice {
            for line in still_waiting(&shared.arc, &req.session, history_trust, None, now_ms)? {
                push_line(&mut evidence, &line);
            }
        }
        // List the turn before it reads the board. One that waited for a command is listed already.
        let (cancel, mut listing) = match listed {
            Some(listed) => listed,
            None => self.open_mailbox(req, Some(key), mailbox),
        };
        let inner_model = (!apart && req.inner_habit() && !req.trust.is_guest()).then_some(model);
        if !apart && inner_model.is_none() {
            let mut board = view.board(now_ms, desk.as_ref());
            let own = |id: &str| heart::copies::same_session(id, &req.session);
            board.without_quoted(quotes.as_deref().unwrap_or_default(), own);
            board.asked.clone_from(&req.message);
            let mut lines = board.lines();
            for line in lines.iter_mut().skip(1) {
                line.text.insert(0, '\n');
            }
            let hide = |text: &str| self.redactor.redact_elsewhere(text);
            can_wait.push_board(&mut evidence, room_left::redacted(lines, hide));
        }
        cancel.beat();
        preparation.next(Phase::Tools);
        let rest = Arc::new(rest::Rest::new(
            self,
            shared.arc.clone(),
            req,
            key,
            &history,
            cut_off.as_ref().map(|(start, _)| *start),
            &mut evidence,
            &mut can_wait,
        ));
        let chat_history = Arc::new(chat_history::ChatHistory::new(
            history.clone(),
            Arc::clone(&self.redactor),
            history_trust,
            req.reply_to.as_ref(),
        ));
        // A clean turn runs on nothing stored and is saved after it.
        let kept = if req.clean_context {
            std::mem::take(&mut history)
        } else {
            Vec::new()
        };
        // Where the turn's own messages start: at its first step when it goes on from one.
        let own = cut_off.as_ref().map_or(history.len(), |(start, _)| *start);
        // `dropped` is how many stored items `turn` no longer holds.
        let stored = |turn: Cow<'_, [Message]>, dropped: usize| -> Vec<Message> {
            let mut saved: Vec<Message> =
                kept.iter().cloned().chain(turn.iter().cloned()).collect();
            chat_history.apply(&mut saved, dropped);
            saved
        };
        preparation.next(Phase::HooksLoad);
        let hooks = Arc::new(self.hooks()?);
        let child_model = child_model.filter(|_| !hands_off(req) && !first_look);
        let mut cfg = self.conversation_turn_config(req, model_name);
        let applies = (!apart && req.transport.as_deref() != Some("subagent"))
            .then(|| self.applies(req, view.whole, req.friend_id.as_deref(), &shared.arc))
            .flatten();
        cfg.remind = applies.clone().map(|a| a as Arc<dyn Remind>);
        preparation.next(Phase::Tools);
        // A clean turn isn't told what the failed one before it did or was shown.
        let (answers, also) = match req.answers.split_first() {
            Some((first, also)) => (first.as_str(), also),
            None => (key, &[][..]),
        };
        // Whether any try at this message, whichever build ran it, told them that the model is
        // stuck. Read before the history is trimmed. What else is still owed there doesn't count:
        // a line about that says nothing to somebody who asks something new.
        if let Some(waiting) = &mut cfg.waiting {
            let saved = if req.clean_context { &kept } else { &history };
            let before = self.goes_on(saved, key, None, saved.len());
            let mut asked = before.map_or_else(Vec::new, |before| before.keys);
            asked.extend([key.to_string(), answers.to_string()]);
            let ours = |turn: &str| {
                let about = ouro_arc::answers(turn);
                asked.iter().any(|key| ouro_arc::answers(key) == about)
            };
            if ouro_core::turn::told_stuck(saved, ours) {
                waiting.stuck_after = None;
            }
        }
        let answering = if req.clean_context {
            Answering::afresh(answers, hands::unanswered::fresh_key())
        } else {
            Answering::new(answers)
        };
        // One of a failed turn, or still owed an answer, goes to another turn until it gets one.
        let owes = !req.answers.is_empty()
            && (req.clean_context
                || !also.is_empty()
                || req.inbound_key.as_deref() != Some(answers));
        // Who asked matters only in a group.
        let asker = (req.group.as_ref()).map(|_| req.friend_id.clone().unwrap_or_default());
        let answering = answering
            .along_with(also)
            .sent_by(asker)
            .written_by(&req.askers)
            .owing(owes);
        // A clean turn isn't given what the chat was told.
        let knows_ms = if req.clean_context { 0 } else { read_ms };
        let answering = hand_off::acting(&shared.arc, &req.session, answering.knowing(knows_ms));
        if !req.clean_context {
            self.mcp_tools.chat_has_heard(&req.session, read_ms, |job| {
                hand_off::chat_heard(&shared.arc, job, &history)
            });
        }
        cfg.message = Some(Arc::new(answering));
        let lets_go = |tools| {
            let asked = (req.reply_to.as_ref(), req.message.as_str());
            self.letting_slow_looks_go(req, &cfg, shared, &hooks, asked, tools)
        };
        let active_tools: Arc<dyn ToolExecutor> = if private_notice {
            // A receipt is for orientation only. It cannot look up the request or send a reply.
            rest.clone()
        } else {
            self.turn_tools(
                shared,
                &req.session,
                Arc::new(CompositeTools::new(vec![
                    rest.clone(),
                    rest.watch(lets_go(chat_tools(
                        req,
                        self.tools_with_subagents(
                            AskedBy {
                                habit: self.new_habit_origin(
                                    req,
                                    cfg.waiting.as_ref().map(|w| w.wait.since_ms),
                                ),
                                friend: req.friend_id.clone(),
                            },
                            shared,
                            &hooks,
                            (
                                self.subagent_turn_config(req, &cfg, &evidence),
                                self.turn_clock(req, shown_ms),
                                self.first_look_config(req, &cfg, shown_ms),
                            ),
                            child_model,
                            (&cancel, cfg.on_backup.clone()),
                        ),
                    ))),
                    Arc::clone(&chat_history) as Arc<dyn ToolExecutor>,
                ])),
            )
        };
        let active_tools: Arc<dyn ToolExecutor> = Arc::new(hands::last_calls::LastCalls::new(
            active_tools,
            self.leaving.clone(),
        ));
        if cut_off.is_some() {
            resume::restore_calls(&history, key, &cfg);
            wrote_already(&mut cfg, &resume::delivered(&history, key));
            if let (Some(w), Some(wait)) = (&mut cfg.waiting, resume::waited(&history, key)) {
                w.wait = wait;
            }
        }
        let log = self.log_sink();
        let stood_in = declined::StoodIn::new(model);
        let turn_sink = self.turn_sink();
        let model = SessionMediaExecutor::new(
            &stood_in,
            self.bundle().root(),
            log.as_ref(),
            self.clock.as_ref(),
            self.bundle().agent.context.clone(),
        );
        let rng = OsRng;
        let sense = turn_sense(req);
        let opening = self.deps(
            &model,
            active_tools.as_ref(),
            &hooks,
            &shared.arc,
            &cancel,
            &rng,
        );
        cancel.beat();
        preparation.next(Phase::SessionStartHooks);
        let injected = ouro_core::turn::session_start(&opening, &cfg);
        if cancel.overtaken() {
            return Ok(report(key, "cancelled", ""));
        }
        preparation.next(Phase::DeskContext);
        if !apart {
            push_line(&mut evidence, &injected.join("\n"));
        }
        // A phone call can't wait for a model to pick, and a turn that goes on was told as it opened.
        let about_tools = applies.clone();
        let picks = applies.filter(|_| sense != "voice");
        let goes_on = cut_off.is_some();
        let user_message = match cut_off {
            Some((_, mut ask)) => {
                if let Some(notice) = self.copies().and_then(|c| c.takeover_notice(&req.session)) {
                    // An `ask` that repeats the message has it already, further down.
                    ask = notice.clone() + &ask.replace(&notice, "");
                }
                Message::user_text(ask)
            }
            None => self.build_user_message(req),
        };
        // The cards go here, and are chosen once the turn holds everything else.
        let before_cards = std::mem::take(&mut evidence);
        let message = user_message.clone();
        let mut user_message = resume::mark(user_message, key);
        user_message.group_all_family = req.group.as_ref().map(|_| view.whole);
        preparation.next(Phase::TurnStartHooks);
        user_message.turn_clock = Some(self.turn_clock(req, shown_ms));
        let started = ouro_core::turn::turn_start(&opening, &cfg, sense, &user_message);
        if cancel.overtaken() {
            return Ok(report(key, "cancelled", ""));
        }
        preparation.next(Phase::Context);
        if let Some(reason) = started.blocked {
            // The prompt never reaches the model, and is not kept.
            let undelivered = listing.as_mut().map_or(0, OwnTurnListing::settle);
            let mut report = self.render(key, ouro_core::turn::blocked_turn(&reason), 0);
            report.undelivered_guidance = undelivered;
            return Ok(self.finish(&cfg, report));
        }
        if !apart {
            push_line(&mut evidence, &started.injected_context.join("\n"));
        }
        let offered = offered_tools(active_tools.as_ref(), cfg.trust);
        let offered_names: Vec<String> = offered.iter().map(|tool| tool.name.clone()).collect();
        if let Some(text) = (about_tools.filter(|_| !goes_on))
            .and_then(|applies| applies.about_tools(&history, &offered_names))
        {
            push_line(&mut evidence, &text);
        }
        // A chat that streams shows the first word without a call, so nothing brings the list there.
        let whole = cfg.waiting.as_ref().is_some_and(|chat| !chat.streams);
        let fresh = !apart && !goes_on && !cancel.is_unasked();
        let asks = alone_with(req).filter(|_| whole && fresh);
        let open_things = asks.and_then(|friend| {
            OpenThings::start(
                Arc::clone(&shared.lister),
                Arc::clone(&self.redactor),
                self.bundle().root().to_path_buf(),
                friend.to_owned(),
                spoken_text(&user_message),
                TelemetryEvent::new("daemon", "open_things", Level::Info, self.clock.now_ms())
                    .attr("session_id", req.session.as_str()),
            )
        });
        cfg.brings = open_things.map(|open| Arc::new(open) as Arc<dyn Brings>);
        if let Some(applies) = picks.as_ref().filter(|_| !goes_on) {
            preparation.next(Phase::SaidBefore);
            let said = applies.opening(
                &shared.picker,
                &user_message,
                &history,
                &offered_names,
                &self.extensions().skills,
                &cancel,
            );
            if cancel.overtaken() {
                return Ok(report(key, "cancelled", ""));
            }
            push_line(&mut evidence, &said.unwrap_or_default());
            cancel.beat();
            preparation.next(Phase::Context);
        }
        // Only an admitted habit consumes a reading. A blocked turn or approval replay
        // must not advance the baseline or claim to have shown a notice.
        if let Some(provider) = inner_model {
            preparation.next(Phase::Board);
            for text in proprioception::inner::with_desk(
                &view,
                Some(provider),
                self.clock.now_ms(),
                desk.as_ref(),
                Some(key),
                &self.redactor,
            ) {
                push_line(&mut evidence, &text);
            }
            preparation.next(Phase::Context);
        }
        let mut version_claim = if !apart && req.hears_release_news() {
            self.version_notice(&shared.arc, &mut evidence, &cancel)
        } else {
            None
        };
        // The evidence rides on the turn's own user message and is saved with it, so `system`
        // stays byte-identical and every earlier turn goes out again exactly as it was cached.
        if show_failed {
            let (text, keys) = match self.failed_before(&shared.arc, req, key)? {
                Some(shown) => shown,
                None => (String::new(), Self::listed_in(&shared.arc, req, key)?),
            };
            push_line(&mut evidence, &text);
            shared.arc.note_failed_turns(key, &keys)?;
        }
        self.append_caller_claims(req, &mut evidence);
        let read = asked.and_then(|asked| self.hear_the_room(&asked, &req.session));
        push_line(&mut evidence, &read.unwrap_or_default());
        let late_skills = |history: &[Message]| match apart {
            true => String::new(),
            false => {
                let told = evidence_sent(req, history_trust, history);
                self.versions.latest().late_skills(&told)
            }
        };
        let after_cards = std::mem::replace(&mut evidence, before_cards);
        // What can wait takes the room that the rest of the turn leaves.
        let before_cards = evidence.len();
        let fixed: f64 = self
            .opening_parts(cfg.trust, &offered, (0, 0))
            .iter()
            .map(|p| p.2)
            .sum();
        let scale = nerves::opening::Opening::scale_for(self.bundle().root(), &cfg.model);
        let after = after_cards.len() + late_skills(&history).len();
        let most = related::context_room(fixed, scale);
        let fits = |bytes| nerves::opening::context_tokens(bytes) <= most;
        can_wait.hide();
        let whole = before_cards + after;
        // A scheduled prompt that names a card gets it as it reads now.
        if let Some(desk) = &desk {
            preparation.next(Phase::DeskContext);
            let topic = Topic::opening(&message, &history);
            // What they show however little room there is comes first, then the sends.
            let room = |least: f64| {
                let least = nerves::opening::context_bytes(least);
                can_wait.show(What::Sent..=What::Sent, now_ms, fits, whole + least);
                let others = can_wait.bytes(whole, now_ms);
                cards_room(fixed + nerves::opening::context_tokens(others), scale)
            };
            let cards = desk.cards(&topic, &history, Some(&message), room, &self.redactor);
            push_line(&mut evidence, &cards.related.unwrap_or_default());
            push_line(&mut evidence, &cards.changed.unwrap_or_default());
            cancel.beat();
            preparation.next(Phase::Context);
        }
        let whole = evidence.len() + after;
        // What the cards show whatever the room can be more than the sends left for it.
        if !fits(can_wait.bytes(whole, now_ms)) {
            can_wait.hide();
        }
        can_wait.show(What::Sent..=What::Backlog, now_ms, fits, whole);
        let board_bytes = can_wait.apply(&mut evidence, before_cards, now_ms);
        push_line(&mut evidence, after_cards.trim_start_matches('\n'));
        let turn_evidence = evidence;
        let with_late_skills = |history: &[Message]| {
            let mut evidence = turn_evidence.clone();
            push_line(&mut evidence, &late_skills(history));
            evidence
        };
        let mut base_evidence = with_late_skills(&history);
        let turn_message = user_message;
        let opening_with = |base: &str, news: &str| {
            let mut evidence = base.to_owned();
            push_line(&mut evidence, news);
            attach_turn_context(&turn_message, &evidence)
        };
        // Before the trim, which may drop the message that carries it.
        let unseen = TrimNotice::unseen(&mut history, history_trust);
        let needed = heart::asks::still_needed(self, &shared.arc, &req.session, &history)?;
        let keep_from = needed.unwrap_or(own).min(own);
        let answers = recent_exchange::room_of(req);
        let attempts = if history_trust < req.trust && own < history.len() {
            TurnGuard::attempts(&history, key)
        } else {
            Vec::new()
        };
        let mut sent = without_thinking(&recent_exchange::left_in(
            history_trust,
            answers.as_ref(),
            &history,
            history.len(),
            &outbound_record::TakenSends::of(&history),
            &attempts,
        ));
        // What only the requests carry takes room too.
        let mut trim_for = |base: &str, news: &str| {
            let mut news = news.to_owned();
            push_line(&mut news, quotes.as_deref().unwrap_or_default());
            sent.push(opening_with(base, &news));
            let (measured, by, budget) = self.measure(&cfg, &offered, &sent);
            let trim = trim_report_with_tools(
                &history, &sent, &budget, measured, keep_from, own, &offered,
            );
            sent.pop();
            (trim, by, budget)
        };
        let mut opening_message = opening_with(&base_evidence, "");
        let (mut trim, mut measured_by, mut budget) = trim_for(&base_evidence, "");
        if let Some(sends) = &imessage_sends {
            let mut news = String::new();
            let mut seen = BTreeSet::new();
            // What the notice adds can itself trim the opening that held the earlier one.
            loop {
                let cycles =
                    !seen.insert((trim.messages_dropped, trim.outputs_before, news.clone()));
                let mut visible = Vec::new();
                // If trimming cycles, tell everything again rather than hide a send whose earlier
                // record was only there in another round.
                if !cycles && !req.clean_context {
                    visible.clone_from(&history);
                    if trim.trimmed() {
                        trim.outputs.apply(&mut visible, 0, self.bundle().root());
                        visible.drain(..trim.messages_dropped);
                    }
                    visible.retain(|message| message.removed.is_none());
                }
                let next = self.imessage_news(req, shared, sends, &visible, history_trust)?;
                if next == news {
                    break;
                }
                news = next;
                opening_message = opening_with(&base_evidence, &news);
                (trim, measured_by, budget) = trim_for(&base_evidence, &news);
                if cycles {
                    break;
                }
            }
        }
        if trim.trimmed() {
            trim.outputs.apply(&mut history, 0, self.bundle().root());
            let (dropped, kept) = history.split_at_mut(trim.messages_dropped);
            outbound_record::keep_send_ids(dropped, kept);
            history.drain(..trim.messages_dropped);
            // The trim may have dropped the message that told of the late skills.
            base_evidence = with_late_skills(&history);
            let news = match &imessage_sends {
                Some(sends) => self.imessage_news(req, shared, sends, &history, history_trust)?,
                None => String::new(),
            };
            opening_message = opening_with(&base_evidence, &news);
            log.emit(
                TelemetryEvent::new(
                    "daemon",
                    "context_trimmed",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("session_id", req.session.as_str())
                .attr("target_tokens", trim.target_tokens)
                .attr("fixed_tokens", budget.fixed_tokens)
                .attr("measured_tokens", trim.measured_tokens)
                .attr("measured_by", measured_by)
                .attr("messages_before", trim.messages_before)
                .attr("messages_dropped", trim.messages_dropped)
                .attr("outputs_dropped", trim.outputs_dropped),
            );
        }
        // Trimming only drops messages from before the turn's own.
        let mine = own - trim.messages_dropped;
        if !req.clean_context {
            cfg.goes_on = self.goes_on(&history, key, None, mine);
        }
        let turn_start = history.len();
        let mut looped = TrimmingExecutor::new(
            &model,
            budget,
            &req.session,
            log.as_ref(),
            self.clock.as_ref(),
            TurnGuard {
                start: turn_start,
                attempts: attempts
                    .into_iter()
                    .filter_map(|at| at.checked_sub(trim.messages_dropped))
                    .collect(),
                evidence_first: true,
            },
            (
                history_trust,
                answers.as_ref(),
                outbound_record::TakenSends::of(&history),
            ),
        );
        looped.imessage = imessage_sends.as_deref().map(|sends| ImessageEvidence {
            daemon: self,
            req,
            shared,
            sends,
            base: &base_evidence,
            history_trust,
        });
        // A retry adds a new opening, and the steps of its earlier attempts are still its own: a
        // refusal covers every attempt of this key.
        looped.keep_from = keep_from - trim.messages_dropped;
        looped.ledger = Some(self.cost_ledger(&shared.arc, &req.session));
        looped.earlier_measure = self.saved_measure(&req.session);
        if let Some(quotes) = quotes {
            looped.only_in_requests(turn_start, quotes);
        }
        let deps = TurnDeps {
            telemetry: &turn_sink,
            ..self.deps(
                &looped,
                active_tools.as_ref(),
                &hooks,
                &shared.arc,
                &cancel,
                &rng,
            )
        };
        looped.state().notice = unseen;
        if trim.trimmed() {
            looped
                .state()
                .note_cut(&chat_history.shown()[..trim.messages_dropped]);
        }
        let note_ran = |history: &[Message]| {
            let tools = receipts::ran(resume::own(history.get(mine..).unwrap_or_default(), key));
            self.steering.note_ran(&req.session, &cancel, tools);
        };
        preparation.next(Phase::Quiet);
        if !cancel.may_ask() {
            return Ok(report(key, "cancelled", ""));
        }
        preparation.next(Phase::Context);
        note_ran(&history);
        // A turn that goes on is opened with the harness's words, not with the message.
        self.steering.note_asked(&cancel, &req.message);
        let checkpointed = RefCell::new(None);
        let before = kept.len() + trim.messages_dropped;
        let on_disk = Cell::new(chat_history::OnDisk {
            dropped: 0,
            end: before + turn_start,
            unsaved,
        });
        let mut checkpoint = |history: &[Message]| {
            note_ran(history);
            let dropped = trim.messages_dropped + looped.dropped();
            let mut saved = stored(looped.saved(history), dropped);
            let since = history.get(turn_start..).unwrap_or_default();
            let answered = since.iter().any(|m| m.role == Role::Assistant);
            let told = version_claim
                .as_ref()
                .and_then(|claim| claim.for_save(&mut saved, key, answered));
            looped.keep_untold(history, turn_opening(&mut saved, key));
            if self.checkpoint_history(&req.session, &saved, &history_gen, told) {
                *checkpointed.borrow_mut() = Some(saved);
                on_disk.set(chat_history::OnDisk {
                    dropped,
                    end: before + history.len(),
                    unsaved: None,
                });
                if !req.clean_context {
                    // At each step, so a turn that dies leaves the latest measure.
                    self.save_measure(&req.session, looped.measure());
                }
                if answered {
                    version_claim = None;
                }
                #[cfg(test)]
                run_test_after_history_checkpoint(&req.session);
                // Calls saved before they run are no step yet: one may be what stops the daemon.
                let stepped = answered && !since.last().is_some_and(Message::has_tool_use);
                if stepped {
                    // Their results are saved with it.
                    for (command, _) in self.left_commands(key) {
                        let _ = command.remove();
                    }
                }
                let noted = if stepped {
                    shared.arc.note_turn_step(key, crate::ENGINE_VERSION)
                } else {
                    shared.arc.note_turn_runs(key, crate::ENGINE_VERSION)
                };
                if let Err(error) = noted {
                    self.sink.emit(
                        TelemetryEvent::new(
                            "daemon",
                            "turn_step_not_noted",
                            Level::Warn,
                            self.clock.now_ms(),
                        )
                        .attr("inbound_key", key)
                        .attr("error", error.to_string()),
                    );
                }
                if let Some(host) = self.sense_host() {
                    host.turn_saved(key);
                }
                let turn = history.get(mine..).unwrap_or_default();
                self.tell_wrote(req, key, &sent_in(turn), &wrote, false);
                self.view(req, &shared.arc, &req.session)
                    .for_board(req)
                    .saved(self.clock.now_ms());
            }
        };
        // Before the turn reads what others ask of its job.
        if let Some(message) = &cfg.message {
            cancel.answers(Arc::clone(message));
        }
        self.stands_still_when_told(&shared.arc, &req.session, &cancel);
        let handed_off = InTurn::begin(
            &shared.arc,
            &self.redactor,
            &req.session,
            &cancel,
            req.trust,
            req.inbound_key.as_deref(),
            heart::asks::goes_on(req.inbound_key.as_deref()),
        );
        handed_off.heeds_its_chat(&cancel);
        let own_jobs = OwnJobs::of_turn(
            &shared.arc,
            &self.redactor,
            &req.session,
            &cancel,
            self.clock.now_ms(),
        );
        let mut waiting = outbound_record::waiting_guidance(
            self.bundle().root(),
            &shared.arc,
            &req.session,
            req.trust,
            &cancel,
        );
        let mut cost = self.own_cost(req, &shared.arc);
        let mut opening = true;
        let mut news = |history: &[Message], step: &mut NewsStep| {
            if first_look {
                return Ok(cost.news().into_iter().collect());
            }
            if apart {
                return Ok(Vec::new());
            }
            // Clean recovery saves after the old history. Consult it for delivery
            // ownership without putting its contents back into the model's request.
            let mut news = waiting(if req.clean_context { &kept } else { history })?;
            news.extend(self.news(req, &shared.arc));
            let jobs = handed_off.news(history);
            // A blank reply can be retried with new guidance on the very same message.
            if !std::mem::take(&mut opening) {
                let from_peer = !news.is_empty() || !jobs.is_empty();
                news.extend(self.news_clock(step, from_peer));
            }
            let related = desk.as_ref().map(|desk| desk.news(history, &self.redactor));
            news.extend(jobs);
            news.extend(related.into_iter().flatten());
            news.extend(own_jobs.news(history));
            news.extend(cost.news());
            news.extend(picks.as_ref().and_then(|applies| {
                applies.after_step(&shared.picker, history, &offered_names, &cancel)
            }));
            Ok(news)
        };
        let running = shared.arc.poll_turn_attempt(key)?.map(|turn| turn.attempts);
        // Read before this check, the number is this attempt's own: it is given up before another
        // starts.
        let running = running.filter(|_| !cancel.is_abandoned());
        let mut keep_result = |result: &ContentBlock| {
            let Some(attempt) = running else { return };
            let call = match result {
                ContentBlock::ToolResult { tool_use_id, .. } => tool_use_id.clone(),
                _ => String::new(),
            };
            let result = [Message::user(vec![result.clone()])];
            let result = prepare_media_compacted_history(
                self.bundle().root(),
                &result,
                &req.session,
                self.sink.as_ref(),
                self.clock.as_ref(),
            );
            let keep = || {
                let result = serde_json::to_value(&result[0].content[0])?;
                shared.arc.keep_call_result(key, attempt, &result)
            };
            // Tried again, because the next attempt takes those after a wait for a sub-agent that
            // has no result for calls that never began.
            let kept = keep().or_else(|_| keep()).or_else(|_| keep());
            if let Err(error) = kept {
                // If this turn is cut off now, the next attempt reads that nobody knows how this
                // call ended, unless a receipt shows it.
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "call_result_not_kept",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("inbound_key", key)
                    .attr("error", error.to_string()),
                );
            }
            // Its end has been read, kept or not. Left there, it would say that no later call began.
            for (command, asked) in self.left_commands(key) {
                if asked.call == call {
                    let _ = command.remove();
                }
            }
        };
        let observer = TurnObserver {
            // Reborrowed so the observer's lifetime can be the local checkpoint's.
            on_delta: on_delta.map(|cb| -> &mut dyn FnMut(&str) { cb }),
            on_step_complete: Some(&mut checkpoint),
            on_call_end: Some(&mut keep_result),
            news: Some(&mut news),
            taken_over: None,
            unheard: None,
        };
        account_idle_notes(&cancel, &history[..mine]);
        // A clean retry drops old words from the prompt, not the receipt that
        // prevents a late live enqueue from presenting the same send again.
        let prior = if req.clean_context {
            &kept
        } else {
            &history[mine..]
        };
        resume::restore_read_notes(prior, key, &cancel);
        preparation.finish();
        let outcome = run_turn_observed(&deps, &cfg, &mut history, opening_message, observer);
        // Another attempt has this turn now, and settles whatever is left of it.
        if cancel.is_abandoned() {
            return Ok(report(key, "cancelled", ""));
        }
        let refused = match &outcome {
            Err(TurnError::Model(ModelError::Refused(reason))) => {
                let tried = models_tried(&cancel, &cfg.model, reason);
                let reason = reason.clone().of_all(&tried);
                let settled =
                    self.settle_refusal(req, key, &reason, &history, listing.as_mut(), false);
                Some(settled.map(|mut report| {
                    report.models_tried = tried;
                    report
                }))
            }
            _ => None,
        };
        own_jobs.end(&history);
        handed_off.end(
            &history,
            outcome.as_ref(),
            (&cfg.model, &cancel),
            self.clock.now_ms(),
        );
        ouro_core::turn::turn_end(&deps, &cfg, sense, &outcome);
        if let Some(result) = refused {
            return result.map(|r| self.finish(&cfg, r));
        }
        let undelivered = listing.as_mut().map_or(0, OwnTurnListing::settle);
        if outcome.is_err() && waits.left() {
            // Being stopped kills the commands that run, so what a step made then isn't whole.
            if self.leaving.is_cancelled()
                && !self.stopping.is_cancelled()
                && !ouro_sandbox::told_to_stop()
                && let Err(error) = shared.arc.note_let_go(key)
            {
                // The next attempt is then told that it was cut off, and goes on all the same.
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "let_go_not_noted",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("inbound_key", key)
                    .attr("error", error.to_string()),
                );
            }
            return Ok(report(key, "in_progress", ""));
        }
        let outcome = outcome
            .map_err(|e| self.name_refused_item(&req.session, e, &looped, before, on_disk.get()))?;
        if show_failed && !answered_or_waits(&outcome) {
            // It was stopped before it dealt with the failed messages it was shown.
            shared.arc.note_failed_turns(key, &[])?;
        }
        let dropped = trim.messages_dropped + looped.dropped();
        let mut saved = stored(looped.saved(&history), dropped);
        looped.keep_untold(&history, turn_opening(&mut saved, key));
        let told = version_claim.as_ref().and_then(|claim| {
            let since = history.get(turn_start..).unwrap_or_default();
            claim.for_save(
                &mut saved,
                key,
                since.iter().any(|m| m.role == Role::Assistant),
            )
        });
        #[cfg(test)]
        run_test_before_final_history_save(&req.session);
        match self.save_history_cas(&req.session, &saved, history_gen.get(), told) {
            Ok(new_gen) => history_gen.set(new_gen),
            Err(error)
                if heart::scheduler::is_occurrence(key)
                    && matches!(outcome, TurnOutcome::Completed { .. })
                    && (rest.decision(&hooks).is_some()
                        || checkpointed.borrow().as_ref() == Some(&saved)
                            && !matches!(&error, DaemonError::History { detail, .. }
                                if detail.starts_with("stale session history generation "))) =>
            {
                let turn = history.get(own - trim.messages_dropped..);
                self.keep_unsaved(&shared.arc, req, turn.unwrap_or_default());
                self.final_save_failed(&req.session, &error);
            }
            Err(error) => {
                let turn = history.get(own - trim.messages_dropped..);
                self.keep_unsaved(&shared.arc, req, turn.unwrap_or_default());
                return Err(error);
            }
        }
        if show_failed && let TurnOutcome::AwaitingApproval(cp) = &outcome {
            shared.arc.hold_failed_turns(key, &cp.id)?;
        }
        if matches!(outcome, TurnOutcome::Completed { .. }) && !req.clean_context {
            let chat = (req.session.as_str(), key, history_trust);
            self.after_answer(shared, chat, saved, stood_in.asked(), summarizes);
        }
        self.view(req, &shared.arc, &req.session)
            .for_board(req)
            .saved(self.clock.now_ms());
        if !req.clean_context {
            // A clean turn's prompt left the stored history out, so it measures none of it.
            self.save_measure(&req.session, looped.measure());
            let chat = req.reply_to.is_some() || turn_sense(req) == "cli";
            if let Some(measure) = looped.measure()
                && chat
                && !apart
                && inner_model.is_none()
                && req.trust == Trust::Family
            {
                let context = (board_bytes, base_evidence.len().saturating_sub(board_bytes));
                self.save_opening(&cfg, &offered, context, measure);
            }
        }
        let finished = matches!(outcome, TurnOutcome::Completed { .. }).then_some(key);
        self.drain_at_boundary(&req.session, finished);
        // The loop's own history keeps every message of the turn, trimmed or not.
        let own = own - trim.messages_dropped;
        let delivered = delivered_by(history.get(own..).unwrap_or_default(), &outcome, sent_in);
        let mut report = self.render(key, outcome, trim.messages_dropped);
        looped.annotate(&mut report);
        report.said = resume::said(&history, key, history.len());
        report.delivered = delivered;
        report.rest = rest.decision(&hooks);
        report.undelivered_guidance = undelivered;
        Ok(self.finish(&cfg, report))
    }

    /// `error` naming the stored history item a provider refused the request for, when it
    /// pointed at one (`messages.N`), so a recovery turn can remove it (`chat_history`).
    /// `before` is how many stored items came before the loop's history, and `on_disk` which
    /// items the saved history holds. An item it doesn't hold isn't named: an older one can look
    /// the same.
    fn name_refused_item(
        &self,
        session: &str,
        error: TurnError,
        looped: &TrimmingExecutor<'_>,
        before: usize,
        on_disk: chat_history::OnDisk,
    ) -> TurnError {
        let TurnError::Model(ModelError::InvalidRequest(detail)) = &error else {
            return error;
        };
        let (Some((message, at)), Ok(history)) = (looped.refused(), self.load_history(session))
        else {
            return error;
        };
        let Some(place) = on_disk.place(before + at) else {
            return error;
        };
        match chat_history::locate(&history, &message, place) {
            Some(item) => TurnError::Model(ModelError::InvalidRequest(
                ouro_core::message::with_stored_item(detail, item + chat_history::FIRST),
            )),
            None => error,
        }
    }

    /// Reports the turn's usage (`turn_usage`), cache reads and writes included, and lists the
    /// events seen so far in `report`.
    fn finish(&self, cfg: &TurnConfig, mut report: TurnReport) -> TurnReport {
        self.sink.emit(
            TelemetryEvent::new("daemon", "turn_usage", Level::Info, self.clock.now_ms())
                .attr("session_id", cfg.session_id.as_str())
                .attr("lane", cfg.lane.as_str())
                .attr("model", cfg.model.as_str())
                .attr("status", report.status.as_str())
                .attr("steps", report.steps)
                .attr("input_tokens", report.input_tokens)
                .attr("output_tokens", report.output_tokens)
                .attr("cache_read_tokens", report.cache_read_tokens)
                .attr("cache_write_tokens", report.cache_write_tokens)
                .attr("trimmed_messages", report.trimmed_messages)
                .attr("overflow_retries", report.overflow_retries),
        );
        report.events = self.sink.names();
        if let Some(message) = &cfg.message {
            match report.status.as_str() {
                // It never replied, so what it ordered or saw may be news to the next one.
                "completed" if message.owes() && !replies(&report) => {}
                "completed" => message.finish(),
                "awaiting_approval" => message.pause(),
                _ => {}
            }
            self.mcp_tools.turn_ended(message);
        }
        report
    }

    /// Runs a journaled turn using an `Arc<dyn ModelExecutor>` so in-process sub-agents spawned
    /// during the turn share the EXACT same live provider/failover model!
    pub fn run_turn_arc(
        &self,
        req: &TurnRequest,
        model: Arc<dyn ModelExecutor>,
    ) -> Result<TurnReport> {
        let m_ref = Arc::clone(&model);
        self.run_turn_journaled_inner(req, m_ref.as_ref(), Some(model), None)
    }

    /// Runs a journaled turn with an `Arc<dyn ModelExecutor>` while forwarding live assistant
    /// text deltas to `on_delta`, as one running text: without the marks between its messages.
    pub fn run_turn_arc_streaming(
        &self,
        req: &TurnRequest,
        model: Arc<dyn ModelExecutor>,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<TurnReport> {
        let m_ref = Arc::clone(&model);
        let mut text_only = |piece: &str| {
            if piece != ouro_core::turn::STEP_END {
                on_delta(piece);
            }
        };
        self.run_turn_journaled_inner(req, m_ref.as_ref(), Some(model), Some(&mut text_only))
    }

    /// `tools`, of which a chat's turn lets slow reads go while whoever wrote has had no word, or
    /// when they write again.
    fn letting_slow_looks_go(
        &self,
        req: &TurnRequest,
        cfg: &TurnConfig,
        shared: &SharedState,
        hooks: &Arc<Hooks>,
        (to, asked): (Option<&ReplyTo>, &str),
        tools: Arc<dyn ToolExecutor>,
    ) -> Arc<dyn ToolExecutor> {
        let Some(to) = to.filter(|_| hands_off(req)) else {
            return tools;
        };
        let chat = heart::looks::Chat {
            session: req.session.clone(),
            trust: req.trust,
            to: to.arguments(),
            asked: asked.into(),
            place: cfg.chat.clone(),
            one_waits: cfg.waiting.as_ref().is_some_and(|w| w.who.is_some()),
            lets_go_after: cfg.waiting.as_ref().and_then(|w| w.lets_go_after),
        };
        Arc::new(heart::looks::Looks::new(
            tools,
            chat,
            Arc::clone(&shared.arc),
            Arc::clone(&self.redactor),
            Arc::clone(hooks),
            Arc::clone(&self.clock),
            (self.looks_soon, self.looks_quick),
        ))
    }

    fn deps<'a>(
        &'a self,
        model: &'a dyn ModelExecutor,
        tools: &'a dyn ToolExecutor,
        hooks: &'a Hooks,
        arc: &'a ArcStore,
        cancel: &'a CancelToken,
        rng: &'a OsRng,
    ) -> TurnDeps<'a> {
        TurnDeps {
            model,
            tools,
            hooks,
            policy: &self.policy,
            approvals: arc,
            telemetry: self.sink.as_ref(),
            redactor: self.redactor.as_ref(),
            clock: self.clock.as_ref(),
            rng,
            cancel,
        }
    }

    fn render(&self, key: &str, outcome: TurnOutcome, trimmed_messages: usize) -> TurnReport {
        let mut r = report(key, "", "");
        r.trimmed_messages = trimmed_messages;
        let set_usage = |r: &mut TurnReport, u: &Usage| {
            r.input_tokens = u.input_tokens;
            r.output_tokens = u.output_tokens;
            r.cache_read_tokens = u.cache_read_tokens;
            r.cache_write_tokens = u.cache_write_tokens;
        };
        match outcome {
            TurnOutcome::Completed { text, steps, usage } => {
                r.status = "completed".into();
                r.text = text;
                r.steps = steps;
                set_usage(&mut r, &usage);
            }
            TurnOutcome::AwaitingApproval(c) => {
                r.status = "awaiting_approval".into();
                r.approval = Some(json!({
                    "checkpoint_id": c.id, "digest": c.digest, "tool": c.tool_call.name,
                    "arguments": c.tool_call.input, "expires_at_ms": c.expires_at_ms,
                    "min_approver_trust": c.min_approver_trust,
                }));
            }
            TurnOutcome::LoopBroken { reason, usage } => {
                r.status = "loop_broken".into();
                r.text = reason.to_string();
                set_usage(&mut r, &usage);
            }
            TurnOutcome::Cancelled => r.status = "cancelled".into(),
            TurnOutcome::BudgetExceeded { usage } => {
                r.status = "budget_exceeded".into();
                set_usage(&mut r, &usage);
            }
            TurnOutcome::TimedOut { usage } => {
                r.status = "timed_out".into();
                set_usage(&mut r, &usage);
            }
        }
        r
    }

    /// Resumes a turn suspended on a digest-bound approval, listed for [`Self::steer_turn`]
    /// while it runs.
    pub fn resume(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
    ) -> Result<TurnReport> {
        self.resume_inner(req, answer, model, None, TurnMailbox::own(req, "cli", None))
    }

    /// Whether this daemon is stopping, and leaves its turns to the next one.
    fn stops(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let (leaving, stopping) = (self.leaving.clone(), self.stopping.clone());
        move || leaving.is_cancelled() || stopping.is_cancelled()
    }

    fn stands_still_when_told(&self, arc: &ArcStore, session: &str, turn: &CancelToken) {
        heart::hand_off::stands_still_when_told(arc, session, turn, self.stops());
    }

    /// Lists what turn `key` has `said` as its answer, when the program that asked is where its words
    /// went. A sense's reply is a send of its own, and what a habit, a scheduled task or a sub-agent
    /// ends with goes to nobody. The yes to an approval can come from anywhere, so the message that
    /// started the turn says who asked. The words are on their way, so a failure is only logged.
    fn list_answer(&self, arc: &ArcStore, key: &str, session: &str, said: &str) {
        if said.is_empty() {
            return;
        }
        let listed = arc.turn_origin(key).and_then(|origin| match origin {
            Some((sense, ..)) if matches!(sense.as_str(), "cli" | "mcp") => {
                let said = self.redactor.redact(said);
                arc.list_answer(key, session, &said, self.clock.now_ms())
            }
            _ => Ok(()),
        });
        if let Err(error) = listed {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "answer_not_listed",
                    Level::Error,
                    self.clock.now_ms(),
                )
                .attr("session_id", session)
                .attr("error", error.to_string()),
            );
        }
    }

    fn tools_with_subagents(
        &self,
        asked: AskedBy,
        shared: &Arc<SharedState>,
        hooks: &Arc<Hooks>,
        (cfg_preview, turn_clock, look): (TurnConfig, ouro_core::TurnClock, Option<TurnConfig>),
        child_model: Option<Arc<dyn ModelExecutor>>,
        (turn, on_backup): (&CancelToken, Option<ouro_core::BackupTeller>),
    ) -> Arc<dyn ToolExecutor> {
        if self.custom_tools.is_some() {
            return Arc::clone(&shared.base_tools);
        }
        let AskedBy {
            habit: origin,
            friend,
        } = asked.clone();
        let base = self.live_tools(shared);
        let message = cfg_preview.message.as_deref();
        let base = hand_off::asked_by(origin.clone(), friend, message, &shared.arc, base);
        let base = heart::scheduler::writing_for(origin, &shared.files, base);
        let bundle = self.bundle();
        let lane = [LaneName::Outward, LaneName::Inner]
            .into_iter()
            .find(|lane| lane.as_str() == cfg_preview.lane)
            .map(|lane| bundle.agent.lane(lane));
        let base: Arc<dyn ToolExecutor> = Arc::new(CompositeTools::new(vec![
            Arc::new(hands::set_effort::EffortTool::new(
                lane.and_then(|lane| lane.provider.as_deref()),
                &cfg_preview.model,
                cfg_preview.effort,
                on_backup,
            )),
            base,
        ]));
        let Some(model) = child_model else {
            return base;
        };
        let starts = |cfg: TurnConfig| {
            let (hooks, cfg) = (Arc::clone(hooks), (cfg, turn_clock.clone()));
            let (model, tools) = (Arc::clone(&model), Arc::clone(&base));
            let whose = (asked.clone(), Some(turn));
            let spawner = self.spawner(shared, hooks, cfg, model, tools, whose);
            with_subagents(Arc::clone(&base), Arc::new(spawner))
        };
        let tools = starts(cfg_preview);
        match look {
            Some(look) => Arc::new(heart::fresh_look::FirstLook::new(tools, starts(look), base)),
            None => tools,
        }
    }

    /// What starts sub-agents for a turn with `cfg`, which run on `model` with `tools`. They stand
    /// still when `turn` does.
    fn spawner(
        &self,
        shared: &SharedState,
        hooks: Arc<Hooks>,
        (cfg, turn_clock): (TurnConfig, ouro_core::TurnClock),
        model: Arc<dyn ModelExecutor>,
        tools: Arc<dyn ToolExecutor>,
        (asked, turn): (AskedBy, Option<&CancelToken>),
    ) -> DaemonSubagentSpawner {
        DaemonSubagentSpawner::new(DaemonSubagentRuntime {
            #[cfg(windows)]
            foreground: self.foreground_scope(&cfg.session_id),
            model,
            tools,
            policy: self.policy.clone(),
            hooks,
            redactor: Arc::clone(&self.redactor),
            clock: Arc::clone(&self.clock),
            rng: Arc::new(OsRng),
            telemetry: Arc::new(self.turn_sink()),
            store: Arc::clone(&shared.arc),
            bundle_root: self.bundle().root().to_path_buf(),
            context: self.bundle().agent.context.clone(),
            context_budget: self.budget(&cfg),
            base: cfg,
            turn_clock,
            turn: turn.cloned(),
            max_depth: 2,
            asked,
            leaving: self.leaving.clone(),
        })
    }

    /// Search only the tools left after narrowing and applying this session's experiments.
    fn turn_tools(
        &self,
        shared: &SharedState,
        session: &str,
        tools: Arc<dyn ToolExecutor>,
    ) -> Arc<dyn ToolExecutor> {
        let (declared, problems) = experiments::load(self.bundle().root());
        for problem in problems {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "experiment_invalid",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("problem", problem),
            );
        }
        let picks = experiments::picks(declared, session, &shared.arc, self.clock.now_ms());
        let tools: Arc<dyn ToolExecutor> = if picks.is_empty() {
            tools
        } else {
            Arc::new(experiments::ExperimentTools {
                inner: tools,
                picks,
                sink: Arc::clone(&self.sink),
                clock: Arc::clone(&self.clock),
            })
        };
        self.versions.latest().discovery(tools)
    }

    fn live_tools(&self, shared: &SharedState) -> Arc<dyn ToolExecutor> {
        let tools = Arc::clone(&shared.base_tools);
        self.versions.live_tools(tools, &self.sink, &self.clock)
    }

    /// Resumes a suspended turn on the caller's `cancel` token: steering it, and guidance left
    /// on the token when it returns, are the caller's.
    pub fn resume_with_cancel(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
        cancel: CancelToken,
    ) -> Result<TurnReport> {
        self.resume_inner(req, answer, model, None, TurnMailbox::Caller(cancel))
    }

    pub fn resume_with_cancel_arc(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: Arc<dyn ModelExecutor>,
        cancel: CancelToken,
    ) -> Result<TurnReport> {
        self.resume_with_cancel_arc_detailed(req, answer, model, cancel)
            .result
    }

    /// Resumes a suspended turn on the caller's `cancel` token, returning its truthful
    /// [`ApprovalDisposition`] and checkpoint-retirement state alongside the turn result.
    pub fn resume_with_cancel_arc_detailed(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: Arc<dyn ModelExecutor>,
        cancel: CancelToken,
    ) -> DaemonResumeOutcome {
        let m_ref = Arc::clone(&model);
        self.resume_inner_detailed(
            req,
            answer,
            m_ref.as_ref(),
            Some(model),
            TurnMailbox::Caller(cancel),
        )
    }

    fn resume_inner(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        mailbox: TurnMailbox,
    ) -> Result<TurnReport> {
        self.resume_inner_detailed(req, answer, model, child_model, mailbox)
            .result
    }

    /// [`Self::resume_uncaught`], whose panic is this turn's failure alone.
    fn resume_inner_detailed(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        mailbox: TurnMailbox,
    ) -> DaemonResumeOutcome {
        ouro_core::panics::catch(|| self.resume_uncaught(req, answer, model, child_model, mailbox))
            .unwrap_or_else(|said| DaemonResumeOutcome {
                disposition: None,
                checkpoint_retired: false,
                result: Err(DaemonError::TurnPanicked(said)),
            })
    }

    fn resume_uncaught(
        &self,
        req: &TurnRequest,
        answer: &ApprovalAnswer,
        model: &dyn ModelExecutor,
        child_model: Option<Arc<dyn ModelExecutor>>,
        mailbox: TurnMailbox,
    ) -> DaemonResumeOutcome {
        let early_err = |err: DaemonError| DaemonResumeOutcome {
            disposition: None,
            checkpoint_retired: false,
            result: Err(err),
        };
        let _turn = self.enter_turn(req);
        self.refresh_bundle();
        let canonical = self.canonical_request(req);
        let req: &TurnRequest = &canonical;
        if req.friend_id.is_none() && req.group.is_none() {
            self.steering.note_a_reader(&req.session);
        }
        // ACP deliberately declines an unanswered call with an already-cancelled
        // token so durable resume records the skipped result without running tools.
        #[cfg(windows)]
        let declining_unanswered = !answer.approved
            && matches!(&mailbox, TurnMailbox::Caller(token) if token.is_cancelled());
        #[cfg(windows)]
        if let Err(error) = self.admit_foreground(&req.session, Some(mailbox.cancel_token())) {
            return early_err(error);
        }
        // A yes given in a chat has let the job go on already, when it came.
        let hold = (self.ensure_state().ok()).filter(|_| answer.approved);
        let hold = hold.and_then(|shared| {
            let in_chat = ouro_sense_host::host::answer_in(&shared.arc, &answer.checkpoint_id);
            match in_chat {
                Ok(None) => heart::hand_off::hold_of(&shared.arc, &req.session),
                _ => None,
            }
        });
        // Until it has the model and the chat to itself.
        let on_hold = match &mailbox {
            TurnMailbox::Caller(cancel) => {
                Some(cancel.alive_while(Alive::WaitingFor("its model and its chat")))
            }
            TurnMailbox::Own { .. } => None,
        };
        // Before the answer is used up: the tool it allows runs only when the turn can go on. A
        // turn its caller already stopped only records the answer, and asks no model.
        let already_stopped =
            matches!(&mailbox, TurnMailbox::Caller(token) if token.is_cancelled());
        if !already_stopped && !self.wait_for_model(req.lane, model) {
            return early_err(DaemonError::ApprovalStillWaits);
        }
        if model.stopped() {
            return early_err(TurnError::Model(ModelError::Cancelled).into());
        }
        let (model_name, pinned) = match self.pin_turn(req.lane, model) {
            Ok(pin) => pin,
            Err(err) => return early_err(err),
        };
        let model: &dyn ModelExecutor = pinned.as_deref().unwrap_or(model);
        let child_model = pinned.clone().or(child_model);
        let waits = WaitsForSignIn::new(model, &model_name, req.lane, self.sign_ins(), None);
        let model: &dyn ModelExecutor = &waits;
        let child_model = self.child_waits(child_model, &model_name, req.lane);
        let summarizes = child_model.clone();
        let shared = match self.ensure_state() {
            Ok(shared) => shared,
            Err(err) => return early_err(err),
        };
        let mut session_lock = self.session_lock(&req.session);
        let _guard = loop {
            if let Some(guard) = self.take_session(&session_lock, &req.session) {
                break guard;
            }
            session_lock = self.session_lock(&req.session);
        };
        drop(on_hold);
        let loaded = match self.load_history_with_generation(&req.session) {
            Ok(loaded) => loaded,
            Err(err) => return early_err(err),
        };
        let mut history = loaded.messages;
        let history_gen = Cell::new(loaded.generation);
        if history.is_empty() {
            return early_err(DaemonError::NoPendingApproval(req.session.clone()));
        }
        mailbox.beat();
        let hooks = match self.hooks() {
            Ok(hooks) => Arc::new(hooks),
            Err(err) => return early_err(err),
        };
        let checkpoint = match shared.arc.get(&answer.checkpoint_id) {
            Ok(checkpoint) => checkpoint,
            Err(error) => return early_err(TurnError::Approval(error).into()),
        };
        // Whoever approved the call, the turn is still the asker's and sees what they may.
        let asker = checkpoint.as_ref().map(|cp| cp.asker_trust);
        let req = &TurnRequest {
            trust: req.trust.min(asker.unwrap_or(req.trust)),
            expects_result: req.expects_result
                || req
                    .session
                    .strip_prefix("scheduled:")
                    .is_some_and(|id| heart::hand_off::of(&shared.arc, id).is_some()),
            ..req.clone()
        };
        // The turn goes on under the board it started with; what came since is its news.
        let mut brought = false;
        if let Some(waiting) = &checkpoint {
            let root = self.bundle().root();
            let unsaved = |history: &[Message]| {
                let (arc, cancel, chat) = (&shared.arc, mailbox.cancel_token(), &req.session);
                let since =
                    outbound_record::since_asked(root, arc, chat, req.trust, cancel, history)?;
                brought = !since.is_empty();
                Ok(since)
            };
            let now = self.clock.now_ms();
            if let Err(e) = resume::bring_back(&mut history, waiting, req.trust, now, unsaved) {
                return early_err(TurnError::HistoryPersist(e).into());
            }
        }
        let origin = checkpoint
            .as_ref()
            .and_then(|cp| resume::asked_at(&history, cp));
        let asked = origin.map_or(&history[..], |i| &history[..=i]);
        let opened = resume::opened(asked);
        let original_key = asked
            .get(opened)
            .and_then(resume::turn_key)
            .map(str::to_owned);
        // Once the approval is used up, only this keeps the failed messages the turn was shown
        // from being told again while it goes on.
        let _going_on = original_key.as_deref().map(|key| self.goes_on_with(key));
        let asked_by = original_key.as_deref();
        let asked_ms = checkpoint.as_ref().and_then(|cp| cp.created_at_ms);
        let read_by_host = matches!(&mailbox, TurnMailbox::Caller(_));
        let (habit_origin, friend) =
            match self.resumed_habit_origin(&shared.arc, &req.session, asked_by) {
                Ok(origin) => origin,
                Err(err) => return early_err(err.into()),
            };
        // What the turn did before it last stopped, which later turns can stand between.
        let earlier = match &original_key {
            Some(key) => resume::own_steps(&history[..opened], key),
            None => Vec::new(),
        };
        let all_of = |history: &[Message]| -> Vec<Message> {
            let since = history.get(opened..).unwrap_or_default();
            earlier.iter().chain(since).cloned().collect()
        };
        // The approver's chat and the session's latest board can have different
        // readers. Only the saved opening can establish a group's original audience.
        let opening = history.get(opened);
        let audience = opening.and_then(|m| m.group_all_family);
        let group = audience.is_some()
            || req.group.is_some()
            || opening.is_some_and(recent_exchange::opened_in_group);
        let opened_whole = if group {
            req.trust == Trust::Family && audience == Some(true)
        } else {
            opening.and_then(recent_exchange::opened_by) == Some(Trust::Family)
        };
        let whole = self.steering.goes_on(&req.session, opened_whole);
        let view = proprioception::now_board::View {
            whole: if group { opened_whole } else { whole },
            ..self.view(req, &shared.arc, &req.session)
        };
        // Outside a group `whole` is from before the approval was asked for.
        let only_family = view.whole && req.trust == Trust::Family;
        let history_trust = if group {
            view.history_trust(req.trust)
        } else {
            req.trust
        };
        let first_look = heart::fresh_look::looks_in(&req.session);
        // The turn goes on under the board it started with; what came since is its news.
        let evidence_ms = self.clock.now_ms();
        let mut evidence = if first_look || history_trust < req.trust {
            self.volatile_context(req, evidence_ms)
        } else {
            self.turn_evidence_at(req, evidence_ms, &mut Default::default())
        };
        let rest = Arc::new(rest::Rest::new(
            self,
            shared.arc.clone(),
            req,
            &answer.checkpoint_id,
            &history,
            Some(opened),
            &mut evidence,
            &mut CanWait::default(),
        ));
        // The resumed turn goes on under the evidence its own user message already carries.
        let mut cfg = self.conversation_turn_config(req, &model_name);
        // Who else is in a group is known only when the approval came from it.
        let applies = (!first_look && (!group || req.group.is_some()))
            .then(|| self.applies(req, view.whole, friend.as_deref(), &shared.arc))
            .flatten();
        cfg.remind = applies.clone().map(|a| a as Arc<dyn Remind>);
        // `req` is the approval's own message, which may be in another place than the question.
        if let Some(w) = &mut cfg.waiting {
            w.thread = None;
        }
        let answers = checkpoint.as_ref().and_then(|cp| cp.answers.clone());
        let message = match (answers, &original_key) {
            (Some(answers), _) => Some(Answering::going_on(answers)),
            // Saved by an older version.
            (None, Some(key)) => Some(Answering::new(key)),
            (None, None) => None,
        };
        // Older versions didn't save which chat a job is for, and others can have joined since.
        cfg.message = message.map(|m| Arc::new(hand_off::acting(&shared.arc, &req.session, m)));
        // The yes can come from anywhere, so the session says which chat goes on.
        let sense = req.session.split(':').next().unwrap_or_default();
        cfg.hedge_silent_model |= ASKED_TWICE_IN.contains(&sense);
        cfg.steps_are_messages |= steps_are_messages(sense);
        let in_chat = HANDS_OFF_IN.contains(&sense) && req.trust >= Trust::Friend;
        let mut tools = self.tools_with_subagents(
            AskedBy {
                habit: habit_origin,
                friend,
            },
            shared,
            &hooks,
            (
                self.subagent_turn_config(req, &cfg, &evidence),
                self.turn_clock(req, evidence_ms),
                self.first_look_config(req, &cfg, evidence_ms),
            ),
            child_model.filter(|_| !in_chat && !first_look),
            (mailbox.cancel_token(), cfg.on_backup.clone()),
        );
        if first_look {
            tools = heart::fresh_look::tools(tools);
        }
        if in_chat {
            let approved = checkpoint.as_ref().map(|cp| cp.tool_call.name.as_str());
            tools = held_in_chat(tools, approved);
        }
        let to = req.reply_to.clone().map(|to| ReplyTo {
            in_reply_to: None,
            ..to
        });
        // The turn may go on behind a note, so what it was asked is in its first message.
        let brief = (all_of(&history).first())
            .map(spoken_text)
            .unwrap_or_default();
        let tools =
            self.letting_slow_looks_go(req, &cfg, shared, &hooks, (to.as_ref(), &brief), tools);
        let active_tools = self.turn_tools(
            shared,
            &req.session,
            Arc::new(CompositeTools::new(vec![rest.clone(), rest.watch(tools)])),
        );
        wrote_already(&mut cfg, &deliveries(&all_of(&history)));
        let log = self.log_sink();
        let stood_in = declined::StoodIn::new(model);
        let turn_sink = self.turn_sink();
        let model = SessionMediaExecutor::new(
            &stood_in,
            self.bundle().root(),
            log.as_ref(),
            self.clock.as_ref(),
            self.bundle().agent.context.clone(),
        );
        if let Some(asked) = original_key.as_deref() {
            cfg.goes_on = self.goes_on(&history, asked, Some(asked), history.len());
        }
        // Everything from here on is new: the turn's evidence is already in the saved history.
        let turn_start = history.len();
        let needed = heart::asks::still_needed(self, &shared.arc, &req.session, &history);
        let needed = match needed {
            Ok(needed) => needed,
            Err(error) => return early_err(error),
        };
        let answers = recent_exchange::room_of(req);
        let (_, _, budget) = self.measure(
            &cfg,
            &offered_tools(active_tools.as_ref(), cfg.trust),
            &without_thinking(&history),
        );
        let mut looped = TrimmingExecutor::new(
            &model,
            budget,
            &req.session,
            log.as_ref(),
            self.clock.as_ref(),
            TurnGuard {
                start: turn_start,
                attempts: if history_trust < req.trust
                    && let Some(key) = &original_key
                {
                    TurnGuard::attempts(&history, key)
                } else {
                    Vec::new()
                },
                evidence_first: false,
            },
            (
                history_trust,
                answers.as_ref(),
                outbound_record::TakenSends::of(&history),
            ),
        );
        looped.ledger = Some(self.cost_ledger(&shared.arc, &req.session));
        looped.earlier_measure = self.saved_measure(&req.session);
        looped.keep_from = original_key
            .as_deref()
            .and_then(|key| resume::span(&history, key))
            .map_or(opened, |(first, _, _)| first)
            .min(needed.unwrap_or(usize::MAX));
        // What only the requests carried isn't saved, so the rest of the turn is given it again.
        let asked = TurnRequest {
            inbound_key: original_key.clone(),
            // An answer to a card names only the session.
            transport: req
                .transport
                .clone()
                .or_else(|| Some(req.session.split_once(':')?.0.into())),
            ..req.clone()
        };
        // A resumed turn has no row that says how long this took.
        let mut untold = self
            .read_notes(&asked)
            .map(|notes| self.notes_at_last(&asked, notes, mailbox.cancel_token()))
            .map(|read| read.unwrap_or_else(NotesRead::failed))
            .unwrap_or_default();
        if !first_look && let Some(quotes) = self.quotes(&asked, &history, only_family, &mut untold)
        {
            looped.only_in_requests(opened, quotes);
        }
        let rng = OsRng;
        let (cancel, mut listing) = self.open_mailbox(req, original_key.as_deref(), mailbox);
        let note_ran = |history: &[Message]| {
            let (before, new) = history.split_at(turn_start.min(history.len()));
            let earlier = original_key.iter().flat_map(|key| resume::own(before, key));
            let tools = receipts::ran(earlier.chain(new));
            self.steering.note_ran(&req.session, &cancel, tools);
        };
        note_ran(&history);
        if let Some(message) = history.get(opened) {
            self.steering.note_asked(&cancel, &spoken_text(message));
        }
        let approvals = if listing.is_some()
            && let Some(key) = original_key.as_deref()
        {
            let origin = match shared.arc.turn_origin(key) {
                Ok(origin) => origin,
                Err(error) => return early_err(error.into()),
            };
            if let Some(origin) = origin {
                let notice = match self.direct_notice(&shared.arc, req, key, origin) {
                    Ok(notice) => notice,
                    Err(error) => return early_err(error),
                };
                Some(
                    shared
                        .arc
                        .for_direct_approval(&answer.checkpoint_id, key, notice),
                )
            } else {
                None
            }
        } else {
            None
        };
        // Before the answer is used up too: a server still starting lists no tools yet, so the
        // call would be refused as unknown.
        let approved = checkpoint
            .as_ref()
            .filter(|cp| answer.approved && cp.stage.is_pending());
        // The next daemon takes the answer, rather than this one starting what the stop cuts off.
        if self.leaving.is_cancelled() && !cancel.is_cancelled() {
            return early_err(DaemonError::ApprovalStillWaits);
        }
        let active_tools = match approved {
            Some(cp) => {
                let ready = hands::approved_call::once_started(
                    &self.mcp_tools,
                    active_tools,
                    &cp.tool_call,
                    &cancel,
                    &self.stopping,
                );
                match ready {
                    Some(tools) => tools,
                    None => return early_err(DaemonError::ApprovalStillWaits),
                }
            }
            None => active_tools,
        };
        let deps = TurnDeps {
            telemetry: &turn_sink,
            ..self.deps(
                &looped,
                active_tools.as_ref(),
                &hooks,
                approvals.as_ref().unwrap_or(&shared.arc),
                &cancel,
                &rng,
            )
        };
        // What this turn has said in the steps the chat kept, an earlier try's included.
        let words = |key: &String| resume::said(&history, key, turn_start);
        let kept_words = RefCell::new(original_key.as_ref().map(words).unwrap_or_default());
        // History persistence during approval resume is fatal and serialized with SQLite
        // checkpoint ownership AND expected-generation CAS: never retire a checkpoint if
        // persisting fails, and never let a stalled writer overwrite history after another
        // process took over ownership or advanced history generation.
        let mut commit_history = |history: &[Message], fence: Option<&HistoryOwnershipFence>| {
            let mut said = String::new();
            let mut answer = None;
            if let Some(key) = &original_key {
                said = resume::said(history, key, turn_start);
                let turn = history.get(turn_start..).unwrap_or_default();
                if !said.is_empty() && ouro_core::turn::finished_reply(turn).is_some() {
                    let origin = shared
                        .arc
                        .turn_origin(key)
                        .map_err(|error| HistoryCommitError::Io(error.to_string()))?;
                    if origin.is_some_and(|(sense, ..)| matches!(sense.as_str(), "cli" | "mcp")) {
                        answer = Some((key.as_str(), said.as_str()));
                    }
                }
            }
            let mut saved = looped.saved(history).into_owned();
            if let Some(key) = &original_key {
                looped.keep_untold(history, turn_opening(&mut saved, key));
            }
            match self.save_history_fenced(
                shared,
                &req.session,
                &saved,
                history_gen.get(),
                fence,
                answer,
            ) {
                Ok(new_gen) => {
                    history_gen.set(new_gen);
                    self.save_measure(&req.session, looped.measure());
                    kept_words.replace(said);
                    view.saved(self.clock.now_ms());
                    Ok(())
                }
                Err(error) => {
                    if let HistoryCommitError::Io(ref detail) = error {
                        self.sink.emit(
                            TelemetryEvent::new(
                                "daemon",
                                "history_checkpoint_failed",
                                Level::Error,
                                self.clock.now_ms(),
                            )
                            .attr("session_id", req.session.as_str())
                            .attr("error", detail.as_str()),
                        );
                    }
                    Err(error)
                }
            }
        };
        cancel.beat();
        let desk = (!first_look)
            .then(|| Desk::seen_by(&view, self.clock.now_ms(), &self.shelf))
            .flatten();
        cancel.beat();
        // Before the turn reads what others ask of its job.
        if let Some(message) = &cfg.message {
            cancel.answers(Arc::clone(message));
        }
        if let Some(hold) = hold {
            heart::hand_off::may_go_on(&shared.arc, &req.session, hold);
        }
        self.stands_still_when_told(&shared.arc, &req.session, &cancel);
        let handed_off = InTurn::begin(
            &shared.arc,
            &self.redactor,
            &req.session,
            &cancel,
            req.trust,
            original_key.as_deref(),
            true,
        );
        handed_off.heeds_its_chat_again(&history, &cancel);
        let own_jobs = OwnJobs::of_turn(
            &shared.arc,
            &self.redactor,
            &req.session,
            &cancel,
            self.clock.now_ms(),
        );
        let mut waiting = outbound_record::waiting_guidance(
            self.bundle().root(),
            &shared.arc,
            &req.session,
            req.trust,
            &cancel,
        );
        let picks = applies.filter(|_| sense != "voice");
        let offered_names: Vec<String> = (offered_tools(active_tools.as_ref(), cfg.trust).iter())
            .map(|tool| tool.name.clone())
            .collect();
        let mut cost = self.own_cost(req, &shared.arc);
        let answered = Some(answer.checkpoint_id.as_str());
        let mut others = match still_waiting(
            &shared.arc,
            &req.session,
            history_trust,
            answered,
            self.clock.now_ms(),
        ) {
            Ok(others) => others,
            Err(err) => return early_err(err),
        };
        let mut news = |history: &[Message], step: &mut NewsStep| {
            if first_look {
                return Ok(cost.news().into_iter().collect());
            }
            let mut news = waiting(history)?;
            let said = view.news(self.clock.now_ms());
            let jobs = handed_off.news(history);
            let from_peer = std::mem::take(&mut brought)
                || !news.is_empty()
                || said.is_some()
                || !jobs.is_empty();
            news.extend(picks.as_ref().and_then(|applies| {
                applies.after_step(&shared.picker, history, &offered_names, &cancel)
            }));
            let others = std::mem::take(&mut others).into_iter();
            news.extend(others.map(|line| format!("{} {line}", ouro_mind::now::NEWS_PREFIX)));
            news.extend(own_jobs.news(history));
            news.extend(cost.news());
            news.extend(said.map(|text| self.redactor.redact(&text)));
            news.extend(self.news_clock(step, from_peer));
            news.extend(
                desk.as_ref()
                    .map(|desk| desk.news(history, &self.redactor))
                    .into_iter()
                    .flatten(),
            );
            news.extend(jobs);
            Ok(news)
        };
        let answering = self
            .sense_host()
            .and_then(|host| host.mailbox_turn(&cancel).map(|key| (host, key)));
        let wrote = Cell::new(0);
        if let Some((_, key)) = &answering {
            let steps = match &checkpoint {
                Some(cp) => resume::with_cut_step(&all_of(&history), cp),
                None => all_of(&history),
            };
            self.tell_wrote(req, key, &deliveries(&steps), &wrote, true);
        }
        let mut saved_step = |history: &[Message]| {
            note_ran(history);
            if let Some((host, key)) = &answering {
                host.turn_saved(key);
                self.tell_wrote(req, key, &deliveries(&all_of(history)), &wrote, false);
            }
        };
        let mut shown = std::collections::HashSet::new();
        let asked_over = history.clone();
        let mut unheard = || {
            let (arc, chat) = (&shared.arc, &req.session);
            let root = (!cancel.pictures_refused()).then(|| self.bundle().root());
            let (asked_ms, asked_by) = (asked_ms.unwrap_or_default(), asked_by.unwrap_or_default());
            let since = in_front::said_since(arc, chat, asked_ms, asked_by);
            let mut since = since.map_err(|e| e.to_string())?;
            let clean = in_front::as_shown(|words| self.redactor.redact(words));
            let sent = asked_over.get(looped.dropped()..).unwrap_or_default();
            // What joined the turn before it asked was part of what it asked about, even when it
            // was read again since.
            let asked_in = in_front::of_turn(sent, asked_by);
            since.retain_mut(|said| {
                said.before = said.early;
                let one = std::slice::from_ref(said);
                !said.early || !in_front::holds_all(one, None, &asked_in, &[], root, &clean)
            });
            // The rest of that is as new to this turn as what came after the request.
            since.iter_mut().for_each(|said| said.before = false);
            self.show_unanswered(&since, chat, read_by_host, &cancel, &mut shown);
            let answer = answering.as_ref().map(|(_, key)| &**key);
            let (.., queued) = cancel.preview_guidance();
            if !in_front::holds_all(&since, answer, sent, &queued, root, clean) {
                cancel.miss_words();
            }
            Ok(())
        };
        let observer = TurnObserver {
            on_step_complete: Some(&mut saved_step),
            news: Some(&mut news),
            unheard: Some(&mut unheard),
            ..TurnObserver::default()
        };
        // Approval can execute a tool before the first model call observes cancellation.
        #[cfg(windows)]
        if cancel.is_cancelled() && !declining_unanswered {
            return early_err(TurnError::Model(ModelError::Cancelled).into());
        }
        account_idle_notes(&cancel, &history[..opened]);
        if let Some(key) = original_key.as_deref() {
            resume::restore_read_notes(&history, key, &cancel);
        }
        let resume = resume_turn_durable(
            &deps,
            &cfg,
            &mut history,
            answer,
            observer,
            Some(&mut commit_history),
        );
        #[cfg(test)]
        if resume.checkpoint_retired
            && matches!(
                &resume.result,
                Err(TurnError::Model(ModelError::Refused(_)))
            )
            && TEST_STOP_AFTER_REFUSAL_RETIRE.with(|stop| stop.replace(false))
        {
            return early_err(DaemonError::ControlApi("stopped after retirement".into()));
        }
        let refused = match (&resume.result, original_key.as_deref()) {
            (Err(TurnError::Model(ModelError::Refused(reason))), Some(key))
                if resume.checkpoint_retired && !cancel.is_abandoned() =>
            {
                let tried = models_tried(deps.cancel, &cfg.model, reason);
                let reason = &reason.clone().of_all(&tried);
                let result = if listing.is_some() {
                    self.settle_refusal(req, key, reason, &history, listing.as_mut(), true)
                } else {
                    // The host closes the original and the approval reply in one transaction.
                    let text = ouro_sense_host::runner::refusal_reply(reason.asked());
                    let mut result = report(key, "refused", &self.redactor.redact(&text));
                    result.refusal_code = ModelError::refusal_category(reason).map(str::to_owned);
                    result.models_tried = tried;
                    result.delivered = resume::delivered(&history, key);
                    Ok(result)
                };
                Some(result)
            }
            _ => None,
        };
        if let Some(key) = original_key.as_deref() {
            self.went_on_with(&shared.arc, key, &resume.result);
        }
        own_jobs.end(&history);
        handed_off.end(
            &history,
            resume.result.as_ref(),
            (&cfg.model, deps.cancel),
            self.clock.now_ms(),
        );
        ouro_core::turn::turn_end(&deps, &cfg, turn_sense(req), &resume.result);
        if matches!(resume.result, Err(TurnError::RefusalRetirement(_)))
            && req.session.starts_with("scheduled:")
            && let Some(key) = original_key.as_deref()
            && let Err(error) =
                heart::asks::keep_refusal_notes(&shared.arc, key, &cancel.steer_notes())
        {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "refusal_notes_not_kept",
                    Level::Error,
                    self.clock.now_ms(),
                )
                .attr("inbound_key", key)
                .attr("error", error.to_string()),
            );
        }
        let undelivered = listing.as_mut().map_or(0, OwnTurnListing::settle);
        let disposition = resume.disposition;
        let checkpoint_retired = resume.checkpoint_retired;
        if let Some(result) = refused {
            return DaemonResumeOutcome {
                disposition,
                checkpoint_retired,
                result,
            };
        }
        // Failed or stopped too, what it said in the steps the chat kept got there. A refusal takes
        // its words back, recorded or not.
        let said = kept_words.take();
        let refused = matches!(
            resume.result,
            Err(TurnError::RefusalRetirement(_) | TurnError::Model(ModelError::Refused(_)))
        );
        let ownership_lost = matches!(
            resume.result,
            Err(TurnError::Approval(
                ouro_core::policy::ApprovalError::AlreadyClaimed(_)
            ))
        );
        if let Some(key) = original_key
            .as_deref()
            .filter(|_| !refused && !ownership_lost)
        {
            self.list_answer(&shared.arc, key, &req.session, &said);
        }
        let outcome = match resume.result {
            Ok(outcome) => outcome,
            Err(TurnError::HistoryPersist(detail)) => {
                return DaemonResumeOutcome {
                    disposition,
                    checkpoint_retired,
                    result: Err(DaemonError::History {
                        path: self.history_path(&req.session),
                        detail,
                    }),
                };
            }
            Err(err) => {
                return DaemonResumeOutcome {
                    disposition,
                    checkpoint_retired,
                    result: Err(err.into()),
                };
            }
        };
        // Another attempt has this turn now, and settles whatever is left of it.
        if cancel.is_abandoned() {
            return DaemonResumeOutcome {
                disposition,
                checkpoint_retired,
                result: Ok(report("resume", "cancelled", "")),
            };
        }
        if matches!(outcome, TurnOutcome::Completed { .. })
            && let Some(key) = original_key.as_deref()
        {
            let chat = (req.session.as_str(), key, history_trust);
            self.after_answer(shared, chat, history.clone(), stood_in.asked(), summarizes);
        }
        self.save_measure(&req.session, looped.measure());
        let finished = original_key
            .as_deref()
            .filter(|_| matches!(outcome, TurnOutcome::Completed { .. }));
        self.drain_at_boundary(&req.session, finished);
        self.after_turn();
        let delivered = delivered_by(&all_of(&history), &outcome, deliveries);
        let mut report = self.render("resume", outcome, 0);
        looped.annotate(&mut report);
        report.delivered = delivered;
        report.rest = rest.decision(&hooks);
        report.undelivered_guidance = undelivered;
        report.said = said;
        report.call_ran = disposition.and_then(|became| match became {
            ApprovalDisposition::Executed => Some(true),
            // A failure can also be a reply that was lost after the call took effect.
            ApprovalDisposition::Failed | ApprovalDisposition::InterruptedUnknown => None,
            _ => Some(false),
        });
        DaemonResumeOutcome {
            disposition,
            checkpoint_retired,
            result: Ok(self.finish(&cfg, report)),
        }
    }

    /// Resolves the session from the pending approval checkpoint (unless overridden) and decides it.
    pub fn decide_approval(
        &self,
        answer: &ApprovalAnswer,
        session_override: Option<&str>,
        lane: LaneName,
        model: &dyn ModelExecutor,
    ) -> Result<TurnReport> {
        let session = self.resolve_approval_session(answer, session_override)?;
        let mut req = TurnRequest::new(&session, "");
        req.lane = lane;
        req.trust = answer.actor_trust;
        self.resume(&req, answer, model)
    }

    pub fn decide_approval_arc(
        &self,
        answer: &ApprovalAnswer,
        session_override: Option<&str>,
        lane: LaneName,
        model: Arc<dyn ModelExecutor>,
    ) -> Result<TurnReport> {
        let session = self.resolve_approval_session(answer, session_override)?;
        self.resume_approval(answer, &session, lane, model, |_| {})
    }

    fn resume_approval(
        &self,
        answer: &ApprovalAnswer,
        session: &str,
        lane: LaneName,
        model: Arc<dyn ModelExecutor>,
        listed: impl FnOnce(&TurnMailbox),
    ) -> Result<TurnReport> {
        let _unsettled = Unsettled::one_more(&self.unsettled);
        let mut req = TurnRequest::new(session, "");
        req.lane = lane;
        req.trust = answer.actor_trust;
        let m_ref = Arc::clone(&model);
        let mailbox = TurnMailbox::own(&req, "cli", None);
        listed(&mailbox);
        self.resume_inner(&req, answer, m_ref.as_ref(), Some(model), mailbox)
    }

    pub(crate) fn resolve_approval_session(
        &self,
        answer: &ApprovalAnswer,
        session_override: Option<&str>,
    ) -> Result<String> {
        let shared = self.ensure_state()?;
        match session_override.filter(|s| !s.is_empty()) {
            Some(s) => Ok(s.to_string()),
            None => shared
                .arc
                .get(&answer.checkpoint_id)
                .map_err(|e| DaemonError::Turn(TurnError::Approval(e)))?
                .map(|cp| cp.session_id)
                .ok_or_else(|| DaemonError::NoPendingApproval(answer.checkpoint_id.clone())),
        }
    }
}

/// Detailed result of resuming an approval checkpoint, preserving its truthful execution
/// disposition and whether the checkpoint was retired even when a subsequent model or
/// history-persistence step fails.
pub struct DaemonResumeOutcome {
    pub disposition: Option<ApprovalDisposition>,
    pub checkpoint_retired: bool,
    pub result: Result<TurnReport>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod approval_durability_tests {
    use super::*;
    use ouro_core::exec::{ManualClock, StopReason, ToolCall, ToolOutcome};
    use ouro_core::message::{Effect, ToolDescriptor};
    use ouro_core::policy::ApprovalStage;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct DeployOnceTool(Arc<AtomicUsize>);

    impl ToolExecutor for DeployOnceTool {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("deploy", "Deploy a release", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true)
                    // So that an iMessage turn holds it too.
                    .in_chat(),
            ]
        }

        fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            if !ctx.approved {
                return ToolOutcome::error("not approved");
            }
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::ok("deployed")
        }
    }

    struct SuspendThenOutageModel {
        outage: AtomicBool,
    }

    impl ModelExecutor for SuspendThenOutageModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            if self.outage.load(Ordering::SeqCst) {
                return Err(ModelError::Unavailable("provider unreachable".into()));
            }
            let has_result = req.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            });
            let events = if has_result {
                vec![
                    Ok(ModelEvent::TextDelta("done".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "call-deploy",
                        "deploy",
                        json!({"release": "v9"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    fn make_test_bundle(dir: &Path) -> PathBuf {
        let root = dir.join("durability.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "durability",
                "outward": {"provider": "synthetic", "model": "synthetic-outward"},
                "inner": {"provider": "synthetic", "model": "synthetic-inner"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Truthful and reversible.").unwrap();
        root
    }

    fn answers(arc: &ArcStore) -> Vec<String> {
        let moments = arc.timeline(&Default::default()).unwrap().into_iter();
        moments
            .filter(|m| m.kind == ouro_arc::MomentKind::Answered)
            .map(|m| m.text)
            .collect()
    }

    /// Notes what is listed as answered just before each save a resumed turn makes.
    fn note_answers_at_each_save(root: PathBuf, seen: Arc<Mutex<Vec<Vec<String>>>>) {
        TEST_BEFORE_FENCED_HISTORY_COMMIT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |_: &str| {
                let listed = answers(&ArcStore::open_bundle(&root).unwrap());
                seen.lock().unwrap().push(listed);
                note_answers_at_each_save(root.clone(), seen.clone());
            }));
        });
    }

    type Reply = std::result::Result<Vec<ModelEvent>, ModelError>;

    /// A step that says `words`, then calls `tool` or ends the turn.
    fn say(words: &str, tool: Option<&str>) -> Reply {
        let mut events = vec![ModelEvent::TextDelta(words.into())];
        let stop = match tool {
            Some(tool) => {
                let id = format!("call-{tool}-{}", words.len());
                let call = ContentBlock::tool_use(id, tool, json!({"release": "v9"}));
                events.push(ModelEvent::Block(call));
                StopReason::ToolUse
            }
            None => StopReason::EndTurn,
        };
        events.push(ModelEvent::Stop(stop));
        Ok(events)
    }

    #[test]
    fn an_answer_that_waited_for_an_approval_is_listed_once_and_only_where_no_sense_sends_it() {
        let refused: fn() -> Reply = || Err(ModelError::Refused("safety".into()));
        let down: fn() -> Reply = || Err(ModelError::Unavailable("down".into()));
        let stopped: fn() -> Reply = || Err(ModelError::Cancelled);
        // Says more, in a step that can't be saved.
        let unsaved: fn() -> Reply = || {
            TEST_FAIL_NEXT_HISTORY_WRITE.with(|cell| cell.set(true));
            say("Nobody reads this again.", Some("peek_session"))
        };
        let mut tried_again = 0;
        for (transport, listed, refuses, fails) in [
            ("cli", true, false, None),
            ("mcp", true, false, None),
            ("imessage", false, false, None),
            ("cli", true, true, Some(refused)),
            ("mcp", true, true, Some(refused)),
            ("cli", true, false, Some(down)),
            ("mcp", true, false, Some(stopped)),
            ("cli", true, false, Some(unsaved)),
            ("imessage", false, false, Some(down)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = make_test_bundle(dir.path());
            let open = || {
                Daemon::open(&root)
                    .unwrap()
                    .with_tools(Box::new(DeployOnceTool(Arc::default())))
            };
            let d = open();
            let ask = |key: &str, text: &str| {
                let mut req = TurnRequest::new("review", text);
                req.inbound_key = Some(key.into());
                req.transport = Some(transport.into());
                req.trust = Trust::Family;
                req
            };
            let answered = |d: &Daemon| answers(&d.arc_store().unwrap());
            let asks = ouro_mind::testing::ScriptedModel::new(Box::new(move |_, _| {
                say("I'll deploy v9.", Some("deploy"))
            }));
            let card = d.run_turn(&ask("original", "deploy it"), &asks).unwrap();
            let card = card.approval.expect(transport);
            let before: &[&str] = if listed { &["I'll deploy v9."] } else { &[] };
            assert_eq!(answered(&d), before, "{transport}");
            drop(d);

            let d = open();
            let answer = ApprovalAnswer {
                checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
                digest: card["digest"].as_str().unwrap().into(),
                approved: true,
                actor_trust: Trust::Family,
            };
            let model = ouro_mind::testing::ScriptedModel::new(Box::new(move |_, step| {
                match (fails, step) {
                    (None, _) => say("It's out.", None),
                    (Some(_), 0) if !refuses => say("It's out.", Some("peek_session")),
                    (Some(fails), _) => fails(),
                }
            }));
            let saves = Arc::new(Mutex::new(Vec::new()));
            note_answers_at_each_save(root.clone(), saves.clone());
            let report = d.decide_approval(&answer, None, LaneName::Outward, &model);
            assert!(fails.is_some() || report.is_ok(), "{transport}");
            assert_eq!(report.is_ok_and(|r| r.status == "refused"), refuses);
            TEST_BEFORE_FENCED_HISTORY_COMMIT.with(|cell| cell.borrow_mut().take());
            // Refused, none of its words are left to read.
            let after: &[&str] = if listed && !refuses {
                &["I'll deploy v9.\n\nIt's out."]
            } else {
                &[]
            };
            assert_eq!(answered(&d), after, "{transport}");
            if fails.is_none() {
                // The final answer is not published ahead of the save that owns it.
                assert_eq!(saves.lock().unwrap().last().unwrap(), before, "{transport}");
            }
            drop(d);
            let d = open();
            assert_eq!(answered(&d), after, "{transport}, after a restart");
            let waits = d.arc_store().unwrap().get(&answer.checkpoint_id).unwrap();
            if waits.is_some() {
                // Its save failed, so it can be tried again. As if the daemon had stopped before it
                // could list anything, and with a next try that says nothing.
                tried_again += 1;
                let db = rusqlite::Connection::open(d.arc_store().unwrap().path()).unwrap();
                let gone = db.execute(
                    "DELETE FROM runtime_blobs WHERE key = 'answer:original'",
                    [],
                );
                assert_eq!(gone.unwrap(), 1);
                assert!(answered(&d).is_empty());
                let model = ouro_mind::testing::ScriptedModel::new(Box::new(move |_, _| down()));
                d.decide_approval(&answer, None, LaneName::Outward, &model)
                    .unwrap_err();
                assert_eq!(model.call_count(), 1);
                let store = d.arc_store().unwrap();
                assert!(store.get(&answer.checkpoint_id).unwrap().is_none());
                assert_eq!(answered(&d), after, "tried again");
            }
        }
        assert_eq!(tried_again, 1);
    }

    #[test]
    fn a_final_answer_whose_approval_history_cannot_be_saved_is_not_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let d = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(DeployOnceTool(Arc::default())));
        let mut req = TurnRequest::new("review", "deploy it");
        req.inbound_key = Some("original".into());
        req.transport = Some("cli".into());
        req.trust = Trust::Family;
        let asks = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
            say("I'll deploy v9.", Some("deploy"))
        }));
        let card = d.run_turn(&req, &asks).unwrap().approval.unwrap();
        let answer = ApprovalAnswer {
            checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
            digest: card["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let model = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
            TEST_FAIL_NEXT_HISTORY_WRITE.with(|cell| cell.set(true));
            say("An unsaved final answer.", None)
        }));
        assert!(
            d.decide_approval(&answer, None, LaneName::Outward, &model)
                .is_err()
        );
        assert_eq!(model.call_count(), 1);
        assert_eq!(answers(&d.arc_store().unwrap()), ["I'll deploy v9."]);
        let query = ouro_arc::query_readonly_sql(
            d.arc_store().unwrap().path(),
            "SELECT answer FROM inbound_journal WHERE idempotency_key = 'original'",
            Default::default(),
        )
        .unwrap();
        assert_eq!(query.rows[0]["answer"], "I'll deploy v9.");
    }

    #[test]
    fn a_turn_that_could_not_be_saved_still_holds_the_chat_at_its_trust() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        let mut req = TurnRequest::new("s", "hi");
        req.trust = Trust::Own;
        daemon.run_turn(&req, &SyntheticModel).unwrap();
        let held = || {
            let saved = daemon.saved_chat("s", Trust::Own).unwrap().unwrap();
            (saved.held_at, daemon.recorded_trust("s").unwrap())
        };
        assert_eq!(held(), (Trust::Own, Some(Trust::Own)));
        let arc = daemon.arc_store().unwrap();
        let unsaved = [Message::assistant_text("PLUMS")];
        outbound_record::keep_unsaved(&root, &arc, "s", Trust::Family, &unsaved, 1).unwrap();
        assert_eq!(held(), (Trust::Family, Some(Trust::Family)));
        assert_eq!(daemon.recorded_trust("other").unwrap(), None);

        // A note from before notes said their trust.
        let queue = outbound_record::pending_dir(&root, "s");
        let note = std::fs::read_dir(queue).unwrap().next().unwrap().unwrap();
        let text = std::fs::read_to_string(note.path()).unwrap();
        std::fs::write(note.path(), text.replace("unsaved:family:", "unsaved:")).unwrap();
        assert_eq!(held(), (Trust::Family, Some(Trust::Own)));
    }

    #[test]
    fn once_turns_are_let_go_a_waiting_one_is_kept_and_a_stopped_one_is_over() {
        struct Stopped(bool);
        impl ModelExecutor for Stopped {
            fn stopped(&self) -> bool {
                self.0
            }
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> std::result::Result<ModelStream, ModelError> {
                unreachable!("nothing is asked")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
        let goes_on = |stopped| daemon.wait_for_model(LaneName::Outward, &Stopped(stopped));
        assert!(goes_on(false) && goes_on(true));
        daemon.let_turns_go();
        assert!(!goes_on(false), "the next daemon has it");
        assert!(
            goes_on(true),
            "this one ends it, so that it never comes back"
        );
        daemon.stopping.cancel();
        assert!(!goes_on(false) && goes_on(true), "the same once it stops");
    }

    #[test]
    fn a_turn_somebody_stops_while_it_waits_is_over_even_if_the_daemon_stops_too() {
        /// Both stops come once the wait has begun, the turn's own only when `.1` says so.
        struct StopsMeanwhile<'a>(&'a CancelToken, bool, AtomicBool);
        impl ModelExecutor for StopsMeanwhile<'_> {
            fn not_yet(&self) -> Option<ouro_core::NotYet> {
                self.2.store(self.1, Ordering::SeqCst);
                self.0.cancel();
                Some(ouro_core::NotYet {
                    provider: "synthetic".into(),
                    why: "the vault is locked".into(),
                })
            }
            fn stopped(&self) -> bool {
                self.2.load(Ordering::SeqCst)
            }
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> std::result::Result<ModelStream, ModelError> {
                unreachable!("nothing is asked")
            }
        }
        for turn_too in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
            let model = StopsMeanwhile(&daemon.stopping, turn_too, AtomicBool::new(false));
            let over = daemon.wait_for_model(LaneName::Outward, &model);
            assert!(daemon.stopping.is_cancelled(), "it waited");
            assert_eq!(over, turn_too, "only the other is for the next daemon");
        }
    }

    #[test]
    fn an_approval_given_once_turns_are_let_go_waits_for_the_next_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(make_test_bundle(dir.path()))
            .unwrap()
            .with_tools(Box::new(DeployOnceTool(runs.clone())));
        let daemon = Arc::new(daemon);
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });
        let mut req = TurnRequest::new("sess-late", "ship v9");
        req.trust = Trust::Family;
        let asked = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        let approval = asked.approval.expect("approval payload");
        let answer = ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        daemon.let_turns_go();
        for approved in [true, false] {
            let answer = ApprovalAnswer {
                approved,
                ..answer.clone()
            };
            let outward = LaneName::Outward;
            let said = daemon.resume_approval(&answer, "sess-late", outward, model.clone(), |_| {});
            assert!(matches!(said, Err(DaemonError::ApprovalStillWaits)));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(daemon.turns_unsettled(None), 0);
        let store = daemon.arc_store().unwrap();
        assert_eq!(
            store.list_approvals(None).unwrap().len(),
            1,
            "it still waits"
        );
    }

    #[test]
    fn a_job_that_stands_still_after_its_yes_asks_no_model_as_the_daemon_ends() {
        for stopped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
            daemon.serves.store(true, Ordering::SeqCst);
            let model = SuspendThenOutageModel {
                outage: AtomicBool::new(false),
            };
            let model: &dyn ModelExecutor = &model;
            // As the turn that goes on after a yes has it: without a journal entry.
            let waits = WaitsForSignIn::new(model, "m", LaneName::Inner, daemon.sign_ins(), None);
            let turn = CancelToken::new();
            let pause = Arc::new(ouro_core::Pause::new(daemon.stops()));
            turn.heed_pause(&pause);
            let request = ModelRequest::new("inner", "m", vec![Message::user_text("go on")]);
            if stopped {
                daemon.stopping.cancel();
            } else {
                daemon.let_turns_go();
            }
            assert!(waits.complete(&request, &turn).is_ok(), "it runs on");
            pause.pause();
            assert!(waits.complete(&request, &turn).is_err());
            assert!(waits.left());
        }
    }

    /// A chat's turn can ask for its answer and for a first word at once, and both are refused.
    #[test]
    fn both_requests_of_a_turn_notice_a_new_sign_in() {
        struct Refuses;
        impl ModelExecutor for Refuses {
            fn complete(
                &self,
                _: &ModelRequest,
                _: &CancelToken,
            ) -> std::result::Result<ModelStream, ModelError> {
                Err(ModelError::SignInRefused {
                    provider: None,
                    why: "revoked".into(),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
        daemon.serves.store(true, Ordering::SeqCst);
        let lane = LaneName::Outward;
        let waits = WaitsForSignIn::new(
            &Refuses as &dyn ModelExecutor,
            "m",
            lane,
            daemon.sign_ins(),
            None,
        );
        let request = ModelRequest::new("outward", "m", vec![Message::user_text("hi")]);
        let turn = CancelToken::new();
        let refused = || {
            let events = daemon.telemetry();
            events
                .iter()
                .filter(|e| e.name == "sign_in_refused")
                .count()
        };
        std::thread::scope(|s| {
            let asked = [(); 2].map(|()| s.spawn(|| waits.complete(&request, &turn).is_ok()));
            let patience = std::time::Duration::from_secs(20);
            let soon = |done: &dyn Fn() -> bool| {
                let until = std::time::Instant::now() + patience;
                while !done() && std::time::Instant::now() < until {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                done()
            };
            let both_wait = soon(&|| refused() == 2);
            {
                let mut lanes = daemon.live_lanes.lock().unwrap();
                let works = SuspendThenOutageModel {
                    outage: AtomicBool::new(false),
                };
                *lanes = Arc::new(lanes.on_outward(Arc::new(works)));
            }
            let both_answer = soon(&|| asked.iter().all(|request| request.is_finished()));
            turn.cancel();
            assert!(both_wait);
            assert!(both_answer, "one still waits for a sign-in it already has");
            assert!(asked.into_iter().all(|request| request.join().unwrap()));
        });
    }

    #[test]
    fn a_later_turn_parses_only_the_cards_that_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let log = |slug: &str, text: &str| {
            let card = root.join("desk/site").join(slug);
            std::fs::create_dir_all(&card).unwrap();
            let task = format!("---\ntitle: {slug}\nstatus: processing\n---\nbody\n");
            std::fs::write(card.join("task.md"), task).unwrap();
            std::fs::write(card.join("log.md"), text).unwrap();
        };
        log(
            "harbour",
            "- The harbour ferry leaves from the north quay.\n",
        );
        log("orchard", "- The plums are ripe by late August.\n");
        let daemon = Daemon::open(&root).unwrap();
        let ask = |session: &str| {
            let model = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
                Ok(vec![
                    ModelEvent::TextDelta("ok".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            }));
            let mut req =
                TurnRequest::new(session, "Which quay does the harbour ferry leave from?");
            req.trust = Trust::Family;
            daemon.run_turn(&req, &model).unwrap();
            let parsed = daemon.shelf.parsed.load(Ordering::SeqCst);
            (parsed, serde_json::to_string(&model.requests()[0]).unwrap())
        };
        let (parsed, prompt) = ask("one");
        assert_eq!(parsed, 2);
        assert!(prompt.contains("leaves from the north quay"), "{prompt}");
        let (parsed, prompt) = ask("two");
        assert_eq!(parsed, 2);
        assert!(prompt.contains("leaves from the north quay"), "{prompt}");
        log(
            "harbour",
            "- The harbour ferry leaves from the south quay.\n",
        );
        let (parsed, prompt) = ask("three");
        assert_eq!(parsed, 3);
        assert!(prompt.contains("leaves from the south quay"), "{prompt}");
    }

    #[test]
    fn evidence_only_a_removed_message_or_a_higher_trust_said_was_not_sent() {
        let said = |trust: Trust| {
            let who = format_trust(trust);
            let block = format!("sense: cli\ntrust: {who} (from the sender)");
            attach_turn_context(&Message::user_text("hi"), &block)
        };
        let mut removed = said(Trust::Acquaintance);
        removed.removed = Some("the agent took it out".into());
        let history = [said(Trust::Family), said(Trust::Acquaintance), removed];
        let mut req = TurnRequest::new("s", "hi");
        req.trust = Trust::Family;
        let sent = |req: &TurnRequest, viewer| evidence_sent(req, viewer, &history).len();
        assert_eq!(sent(&req, Trust::Family), 2);
        assert_eq!(sent(&req, Trust::Acquaintance), 1);
        // A Family sender in a group with someone unknown in it reads the history as a friend.
        assert_eq!(sent(&req, Trust::Friend), 1);
        req.clean_context = true;
        assert_eq!(sent(&req, Trust::Family), 0);
    }

    #[test]
    fn direct_approval_refusal_is_visible_before_the_daemon_finishes_settlement() {
        for transport in ["mcp", "cli"] {
            let dir = tempfile::tempdir().unwrap();
            let root = make_test_bundle(dir.path());
            let runs = Arc::new(AtomicUsize::new(0));
            let d = Daemon::open(&root)
                .unwrap()
                .with_tools(Box::new(DeployOnceTool(runs.clone())));
            let mut req = TurnRequest::new("review", "PRIVATE_DIRECT_REQUEST");
            req.inbound_key = Some("original".into());
            req.transport = Some(transport.into());
            req.trust = Trust::Family;
            let first = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
                say("I'll deploy v9.", Some("deploy"))
            }));
            let card = d.run_turn(&req, &first).unwrap().approval.unwrap();
            let answer = ApprovalAnswer {
                checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
                digest: card["digest"].as_str().unwrap().into(),
                approved: true,
                actor_trust: Trust::Family,
            };
            let refusing =
                ouro_mind::testing::ScriptedModel::failing(ModelError::Refused("safety".into()));
            TEST_STOP_AFTER_REFUSAL_RETIRE.with(|stop| stop.set(true));
            let error = d
                .decide_approval(&answer, None, LaneName::Outward, &refusing)
                .unwrap_err();
            assert!(error.to_string().contains("stopped after retirement"));
            drop(d);
            let restarted = Daemon::open(&root).unwrap();
            let store = restarted.arc_store().unwrap();
            assert_eq!(
                store
                    .get_approval_checkpoint_and_disposition(&answer.checkpoint_id)
                    .unwrap(),
                (None, Some(ApprovalDisposition::Executed))
            );
            // The first reader after a restart must be safe, without a repair pass.
            assert!(
                !restarted
                    .read_conversation(&req.session)
                    .unwrap()
                    .to_string()
                    .contains("PRIVATE_DIRECT_REQUEST")
            );
            assert!(store.turn_refused("original").unwrap());
            assert_eq!(store.list_scheduled_tasks().unwrap().len(), 1);
            assert_eq!(
                store.take_refusal_receipts(&req.session, None, 1).unwrap(),
                usize::from(transport == "mcp")
            );
            assert_eq!(
                store.take_refusal_receipts(&req.session, None, 2).unwrap(),
                0
            );
            assert_eq!(restarted.turn_end(&req).unwrap().unwrap().status, "refused");
            assert_eq!(
                restarted.run_turn(&req, &refusing).unwrap().status,
                "refused"
            );
            assert_eq!(refusing.call_count(), 1);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_live_steer_consumed_before_approval_stays_masked_after_refusal() {
        check_live_steer_after_approval(false);
    }

    #[test]
    fn a_sense_crash_at_retirement_keeps_consumed_guidance_out_of_peek() {
        check_live_steer_after_approval(true);
    }

    fn check_live_steer_after_approval(crash_before_host_settlement: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let d = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_extra_tools(Arc::new(DeployOnceTool(Arc::default()))),
        );
        let session = "mcp:local:review";
        let mut req = TurnRequest::new(session, "review");
        req.transport = Some("mcp".into());
        req.inbound_key = Some("original".into());
        req.trust = Trust::Family;
        let helper = Arc::clone(&d);
        let note = Arc::new(OnceLock::new());
        let id = note.clone();
        let model = ouro_mind::testing::ScriptedModel::new(Box::new(move |request, step| {
            let call = if step == 0 {
                let steer = ToolCall {
                    id: "steer".into(),
                    name: "steer_session".into(),
                    input: json!({"session": session, "guidance": "LIVE_BEFORE_APPROVAL"}),
                };
                let result = helper
                    .run_tool_unattended("helper", Trust::Family, &steer, None)
                    .unwrap();
                assert!(!result.is_error, "{}", result.content);
                let receipt: Value = serde_json::from_str(&result.content).unwrap();
                assert!(receipt["seen"].as_str().unwrap().contains("running turn"));
                id.set(receipt["id"].as_str().unwrap().to_owned()).unwrap();
                ContentBlock::tool_use("look", "sense_status", json!({}))
            } else {
                assert!(
                    serde_json::to_string(request)
                        .unwrap()
                        .contains("LIVE_BEFORE_APPROVAL")
                );
                ContentBlock::tool_use("call-deploy", "deploy", json!({"release": "v9"}))
            };
            Ok(vec![
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        }));
        let card = d.run_turn(&req, &model).unwrap().approval.unwrap();
        drop(model);
        drop(d);
        let d = Daemon::open(&root)
            .unwrap()
            .with_extra_tools(Arc::new(DeployOnceTool(Arc::default())));
        let answer = ApprovalAnswer {
            checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
            digest: card["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let refusing =
            ouro_mind::testing::ScriptedModel::failing(ModelError::Refused("safety".into()));
        if crash_before_host_settlement {
            TEST_STOP_AFTER_REFUSAL_RETIRE.with(|stop| stop.set(true));
            let result = d.resume_with_cancel_arc_detailed(
                &req,
                &answer,
                Arc::new(refusing),
                CancelToken::new(),
            );
            assert!(
                result
                    .result
                    .unwrap_err()
                    .to_string()
                    .contains("stopped after retirement")
            );
            let store = d.arc_store().unwrap();
            assert_eq!(
                store
                    .retired_refusal(&answer.checkpoint_id)
                    .unwrap()
                    .as_deref(),
                Some("safety")
            );
            assert!(store.list_scheduled_tasks().unwrap().is_empty());
        } else {
            assert_eq!(
                d.decide_approval(&answer, None, LaneName::Outward, &refusing)
                    .unwrap()
                    .status,
                "refused"
            );
        }
        drop(d);
        let d = Daemon::open(&root).unwrap();
        let peek = d
            .run_tool_unattended(
                "helper",
                Trust::Family,
                &ToolCall {
                    id: "peek".into(),
                    name: "peek_session".into(),
                    input: json!({"session":session}),
                },
                None,
            )
            .unwrap();
        assert!(
            !peek.is_error && !peek.content.contains("LIVE_BEFORE_APPROVAL"),
            "{}",
            peek.content
        );
        let data: Value = serde_json::from_str(&peek.content).unwrap();
        let entry = data["newest_first"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == note.get().unwrap().as_str())
            .unwrap();
        assert_eq!(entry["kind"], "steer_delivered");
        assert_eq!(entry["text"], "[guidance for a refused turn]");
    }

    #[test]
    fn an_uncommitted_approval_refusal_cannot_replace_another_owner_or_queue_a_notice() {
        use ouro_core::policy::ApprovalError;
        use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRunner};
        for (sense, competing_owner) in [(false, true), (false, false), (true, true), (true, false)]
        {
            let dir = tempfile::tempdir().unwrap();
            let root = make_test_bundle(dir.path());
            let runs = Arc::new(AtomicUsize::new(0));
            let d = Arc::new(
                Daemon::open(&root)
                    .unwrap()
                    .with_tools(Box::new(DeployOnceTool(runs.clone()))),
            );
            let mut req = TurnRequest::new("review", "review");
            req.inbound_key = Some("original".into());
            req.transport = Some("mcp".into());
            req.trust = Trust::Family;
            let first = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
                say("I'll deploy v9.", Some("deploy"))
            }));
            let card = d.run_turn(&req, &first).unwrap().approval.unwrap();
            let answer = ApprovalAnswer {
                checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
                digest: card["digest"].as_str().unwrap().into(),
                approved: true,
                actor_trust: Trust::Family,
            };
            let id = answer.checkpoint_id.clone();
            let winner = ArcStore::open_bundle(&root).unwrap();
            let refusing = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
                move |_, step| {
                    if step == 0 {
                        return say("You asked for v9.", Some("peek_session"));
                    }
                    if competing_owner {
                        winner
                            .retire_approval_with_disposition(&id, ApprovalDisposition::Executed)
                            .unwrap();
                    } else {
                        rusqlite::Connection::open(winner.path())
                            .unwrap()
                            .execute_batch(
                                "CREATE TRIGGER fail_retire BEFORE INSERT ON side_effect_payloads
                                 WHEN NEW.idempotency_key LIKE 'approval_refusal:%'
                                 BEGIN SELECT RAISE(ABORT, 'retirement write failed'); END;",
                            )
                            .unwrap();
                    }
                    Err(ModelError::Refused("safety".into()))
                },
            )));
            if sense {
                let runner = crate::sense_bridge::DaemonTurnRunner::new(
                    d.clone(),
                    refusing.clone(),
                    LaneName::Outward,
                );
                let result = runner.resume_with_disposition(
                    &req.session,
                    &ApprovalDecision {
                        checkpoint_id: answer.checkpoint_id.clone(),
                        digest: answer.digest.clone(),
                        approved: true,
                        actor_trust: Trust::Family,
                        sender: None,
                        group: None,
                        reply_to: None,
                    },
                    &CancelToken::new(),
                );
                assert!(!result.checkpoint_retired);
                assert_eq!(result.reply, TurnReply::RefusalUnconfirmed);
            } else {
                let err = d
                    .decide_approval(&answer, None, LaneName::Outward, refusing.as_ref())
                    .unwrap_err();
                let DaemonError::Turn(TurnError::RefusalRetirement(cause)) = err else {
                    panic!("expected a refusal retirement error, got {err:?}");
                };
                match cause {
                    ApprovalError::AlreadyClaimed(_) => assert!(competing_owner),
                    ApprovalError::Store(text) => {
                        assert!(!competing_owner && text.contains("retirement write failed"))
                    }
                    other => panic!("unexpected retirement cause: {other:?}"),
                }
            }
            let store = d.arc_store().unwrap();
            let (checkpoint, disposition) = store
                .get_approval_checkpoint_and_disposition(&answer.checkpoint_id)
                .unwrap();
            assert_eq!(
                disposition,
                competing_owner.then_some(ApprovalDisposition::Executed)
            );
            assert_eq!(checkpoint.is_some(), !competing_owner);
            assert_eq!(store.retired_refusal(&answer.checkpoint_id).unwrap(), None);
            assert!(!store.turn_refused("original").unwrap());
            // An unconfirmed refusal cannot erase an earlier answer, or the winning owner's.
            // None of the refusing attempt's new words are published.
            assert_eq!(answers(&store), ["I'll deploy v9."]);
            assert_eq!(
                store.take_refusal_receipts(&req.session, None, 1).unwrap(),
                0
            );
            assert!(store.list_scheduled_tasks().unwrap().is_empty());
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            assert_eq!(refusing.call_count(), 2);
        }
    }

    #[test]
    fn a_refusal_after_approval_keeps_the_effect_and_never_resumes_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let root = make_test_bundle(dir.path());
        let open = || {
            Daemon::open(&root)
                .unwrap()
                .with_tools(Box::new(DeployOnceTool(calls.clone())))
        };
        let daemon = open();
        let mut req = TurnRequest::new("mcp:local:test", "ORIGINAL_ONLY");
        req.transport = Some("mcp".into());
        req.inbound_key = Some("paused".into());
        req.trust = Trust::Family;
        let note_for = |session, id, text| {
            daemon
                .outbound_recorder("steer_session")
                .note(session, "helper", id, text, daemon.clock().now_ms())
                .0
        };
        let earlier = note_for(&req.session, "earlier", "EARLIER_NOTE");
        daemon
            .run_turn(&TurnRequest::new(&req.session, "hello"), &SyntheticModel)
            .unwrap();
        let idle = note_for(&req.session, "idle", "IDLE_BEFORE_APPROVAL");
        let other = note_for("mcp:local:other", "other", "OTHER_NOTE");
        let first = SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        };
        let approval = daemon.run_turn(&req, &first).unwrap().approval.unwrap();
        let answer = ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let (note, _, _) = daemon.outbound_recorder("steer_session").note(
            &req.session,
            "helper",
            "note1",
            "WAITING_AT_APPROVAL",
            daemon.clock().now_ms(),
        );
        drop(daemon);
        let daemon = open();
        // The note makes it ask whether the call still goes, and the turn after it is refused.
        let asked = AtomicBool::new(false);
        let refusing = ouro_mind::testing::ScriptedModel::new(Box::new(move |_, _| {
            if asked.swap(true, Ordering::SeqCst) {
                return Err(ModelError::Refused("safety".into()));
            }
            let run = ModelEvent::TextDelta("RUN".into());
            Ok(vec![run, ModelEvent::Stop(StopReason::EndTurn)])
        }));
        let ended = daemon
            .decide_approval(&answer, None, LaneName::Outward, &refusing)
            .unwrap();
        assert_eq!(ended.status, "refused");
        assert_eq!(daemon.turn_end(&req).unwrap().unwrap().status, "refused");
        assert_eq!(daemon.run_turn(&req, &first).unwrap().status, "refused");
        assert!(
            daemon
                .arc_store()
                .unwrap()
                .get(&answer.checkpoint_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(refusing.call_count(), 2);
        let store = daemon.arc_store().unwrap();
        assert_eq!(store.refused_steer_read(&idle).unwrap(), Some(true));
        assert_eq!(store.refused_steer_read(&earlier).unwrap(), None);
        assert_eq!(store.refused_steer_read(&other).unwrap(), None);
        assert!(
            serde_json::to_string(&refusing.requests()[0])
                .unwrap()
                .contains("WAITING_AT_APPROVAL")
        );
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .refused_steer_read(&note)
                .unwrap(),
            Some(true)
        );
        let next = ouro_mind::testing::ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ModelEvent::TextDelta("ok".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        }));
        daemon
            .run_turn(&TurnRequest::new(&req.session, "next"), &next)
            .unwrap();
        let prompt = serde_json::to_string(&next.requests()[0]).unwrap();
        assert!(
            !prompt.contains("WAITING_AT_APPROVAL") && !prompt.contains("IDLE_BEFORE_APPROVAL")
        );
        assert!(prompt.contains("EARLIER_NOTE"));
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_identity_unresolved_command_blocks_its_turn_until_settled() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        let store = daemon.arc_store().unwrap();
        let mut request = TurnRequest::new("desk", "synthetic");
        request.inbound_key = Some("identity-replay".into());
        let mut payload = json!(request);
        let owner = json!({"boot": "synthetic-prior-owner"});
        payload["owner"] = owner.clone();
        store
            .record_inbound(
                &InboundEvent {
                    transport: "cli",
                    idempotency_key: "identity-replay",
                    payload: &payload,
                },
                1,
            )
            .unwrap();
        store.begin_turn("identity-replay", 3, 1).unwrap();
        let commands = root.join("state/foreground");
        std::fs::create_dir_all(&commands).unwrap();
        let command = commands.join("synthetic.json");
        std::fs::write(
            &command,
            json!({
                "owner": owner, "pid": null, "start": 42, "container": null,
            })
            .to_string(),
        )
        .unwrap();
        assert!(daemon.recover_turns(|_| true).unwrap().is_empty());
        assert!(daemon.has_turns_in_doubt());
        // Only this test's own unresolved record is removed; no process was inspected/signalled.
        std::fs::remove_file(&command).unwrap();
        assert_eq!(daemon.recover_turns(|_| true).unwrap().len(), 1);
        assert!(!daemon.has_turns_in_doubt());
    }

    #[cfg(windows)]
    #[test]
    fn windows_prior_owner_publishes_a_command_between_scan_and_owner_death() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        let store = daemon.arc_store().unwrap();
        let mut request = TurnRequest::new("desk", "hello");
        request.inbound_key = Some("late".into());
        let mut payload = json!(request);
        payload["owner"] = json!({"boot":"prior"});
        store
            .record_inbound(
                &InboundEvent {
                    transport: "cli",
                    idempotency_key: "late",
                    payload: &payload,
                },
                1,
            )
            .unwrap();
        store.begin_turn("late", 3, 1).unwrap();
        let path = root.join("state/foreground-jobs/late.job");
        let waiting = "{\"session\":\"desk\",\"invocation\":\"late\"}\nobserving\n";
        let recovered = daemon
            .recover_turns(|_| {
                std::fs::write(&path, waiting).unwrap();
                true
            })
            .unwrap();
        assert!(
            recovered.is_empty(),
            "the command appeared before the prior owner died"
        );
        std::fs::write(&path, format!("{waiting}exited\n")).unwrap();
        assert_eq!(daemon.recover_turns(|_| true).unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_cancelled_control_approval_leaves_checkpoint_and_tool_untouched() {
        cancelled_control_approval(None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_cancelled_decide_checkpoint_leaves_checkpoint_and_tool_untouched() {
        cancelled_control_approval(Some("decide_checkpoint"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_cancelled_decide_approval_leaves_checkpoint_and_tool_untouched() {
        cancelled_control_approval(Some("decide-approval"));
    }

    #[cfg(windows)]
    fn cancelled_control_approval(action: Option<&'static str>) {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let daemon = Arc::new(
            Daemon::open(&root)
                .unwrap()
                .with_tools(Box::new(DeployOnceTool(runs.clone()))),
        );
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });
        let mut req = TurnRequest::new("desk", "synthetic");
        req.trust = Trust::Family;
        let approval = daemon
            .run_turn(&req, model.as_ref())
            .unwrap()
            .approval
            .unwrap();
        let id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let body = json!({"checkpoint_id":id,"approved":true,"digest":approval["digest"]});
        let server =
            ControlServer::start(daemon.clone(), model, None, ControlConfig::default()).unwrap();
        let gate = root.join("state/foreground-jobs/approval.job");
        std::fs::write(
            &gate,
            "{\"session\":\"desk\",\"invocation\":\"approval\"}\nobserving\n",
        )
        .unwrap();
        let client = server.client();
        let deciding = std::thread::spawn({
            let id = id.clone();
            let body = body.clone();
            move || match action {
                Some(name) => client.action(name, &body),
                None => client.decide_approval(&id, &body),
            }
        });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !daemon.foreground_exits.sessions().contains("desk") {
            assert!(!deciding.is_finished() && std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        let cancelled = server.client().cancel_turn("desk").unwrap()["cancelled"] == true;
        while cancelled && !deciding.is_finished() {
            assert!(
                std::time::Instant::now() < until,
                "cancellation waited for exit proof"
            );
            std::thread::yield_now();
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(daemon.arc_store().unwrap().get(&id).unwrap().is_some());
        std::fs::write(
            gate,
            "{\"session\":\"desk\",\"invocation\":\"approval\"}\nobserving\nexited\n",
        )
        .unwrap();
        daemon.interrupted_turns().unwrap();
        let result = deciding.join().unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 0, "late execution: {result:?}");
        assert!(cancelled);
        let error = result.unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(daemon.arc_store().unwrap().get(&id).unwrap().is_some());
        if let Some(name) = action {
            let reply = server.client().action(name, &body).unwrap();
            assert_eq!(reply["action"], name);
            assert_eq!(reply["outcome"]["target"]["id"], id);
            assert_eq!(reply["decision"], "approve");
        } else {
            server.client().decide_approval(&id, &body).unwrap();
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[cfg(windows)]
    #[test]
    fn windows_direct_approval_does_not_consume_a_checkpoint_before_exit() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(DeployOnceTool(runs.clone())));
        let model = SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        };
        let mut req = TurnRequest::new("desk", "synthetic");
        req.trust = Trust::Family;
        let cp = daemon.run_turn(&req, &model).unwrap().approval.unwrap();
        let answer = ApprovalAnswer {
            checkpoint_id: cp["checkpoint_id"].as_str().unwrap().into(),
            digest: cp["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let gates = root.join("state/foreground-jobs");
        std::fs::create_dir_all(&gates).unwrap();
        let path = gates.join("pending.job");
        let waiting = "{\"session\":\"desk\",\"invocation\":\"pending\"}\nobserving\n";
        std::fs::write(&path, waiting).unwrap();
        let decide = || daemon.decide_approval(&answer, None, LaneName::Outward, &model);
        assert!(
            decide().is_err(),
            "a standalone caller must not claim the approval"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            daemon
                .arc_store()
                .unwrap()
                .get(&answer.checkpoint_id)
                .unwrap()
                .is_some()
        );
        std::fs::write(path, format!("{waiting}exited\n")).unwrap();
        assert_eq!(decide().unwrap().status, "completed");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// #4247, #4248: an older build cleared the send and logged that it had.
    #[test]
    fn a_daemon_starting_on_an_older_builds_database_wont_repeat_a_send_it_gave_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let send = |arc: &ArcStore, key: &str, at| {
            let attempt = ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: false,
                can_reconcile: false,
            };
            arc.begin_side_effect_with_payload(&attempt, &json!({}), None, at)
                .unwrap()
        };
        {
            let arc = ArcStore::open_bundle(&root).unwrap();
            for key in ["given up", "never sent"] {
                send(&arc, key, 1);
                arc.clear_side_effect(key, 100_000_000).unwrap();
            }
            arc.append_flight_event(
                "1970-01-02",
                &json!({"event": "side_effect.given_up", "idempotency_key": "given up",
                    "at_ms": 100_000_000}),
            )
            .unwrap();
        }
        let daemon = Daemon::open(&root).unwrap();
        let arc = &daemon.ensure_state().unwrap().arc;
        let again = send(arc, "given up", 100_000_001);
        assert!(
            matches!(
                again,
                ouro_arc::SideEffectWithPayloadOutcome::Existing { .. }
            ),
            "{again:?}"
        );
        let again = send(arc, "never sent", 100_000_001);
        assert!(
            matches!(
                again,
                ouro_arc::SideEffectWithPayloadOutcome::Started { .. }
            ),
            "{again:?}"
        );
    }

    #[test]
    fn a_subagent_and_its_parent_ordering_the_same_thing_use_two_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
        let mut req = TurnRequest::new("s", "order a lamp for each of us");
        req.inbound_key = Some("m1".into());
        let parent = daemon.lane_turn_config(&req, "m");
        let child = daemon.subagent_turn_config(&req, &parent, "");
        let lamp = json!({"item": "lamp"});
        let key = |cfg: &TurnConfig| cfg.cause.as_ref().unwrap().action_key("order", &lamp);
        assert_ne!(key(&parent), key(&child));
    }

    #[test]
    fn a_subagent_is_not_asked_whether_to_save_its_parents_message() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(make_test_bundle(dir.path())).unwrap();
        let mut req = TurnRequest::new("imessage:kit", "grams please");
        req.trust = Trust::Family;
        req.reply_to = Some(ouro_sense_host::runner::ReplyTo {
            sense: "imessage".into(),
            conversation_id: "kit".into(),
            message_id: Some("m1".into()),
            in_reply_to: None,
        });
        let mut evidence = daemon.turn_evidence_at(&req, 0, &mut Default::default());
        assert!(evidence.contains(REMARK));
        push_line(&mut evidence, "Kit likes tea.");
        let parent = daemon.conversation_turn_config(&req, "m");
        let child = daemon.subagent_turn_config(&req, &parent, &evidence);
        let told = |words: &str| child.system.iter().any(|block| block.text.contains(words));
        assert!(told("Kit likes tea.") && !told(REMARK));
    }

    #[test]
    fn daemon_resume_retains_checkpoint_on_history_save_failure_and_propagates_interrupted_unknown()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(ManualClock::new(1_000_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(clock)
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        let mut req = TurnRequest::new("sess-durability", "ship v9");
        req.trust = Trust::Family;
        let suspended = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        assert_eq!(suspended.status, "awaiting_approval");
        let approval = suspended.approval.expect("approval payload");
        let cp_id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let digest = approval["digest"].as_str().unwrap().to_string();

        // Simulate a crash mid-Executing in SQLite.
        let shared = daemon.ensure_state().unwrap();
        let mut cp = shared.arc.get(&cp_id).unwrap().unwrap();
        cp.stage = ApprovalStage::executing_unowned(true);
        shared.arc.put(&cp).unwrap();

        let answer = ApprovalAnswer {
            checkpoint_id: cp_id.clone(),
            digest,
            approved: true,
            actor_trust: Trust::Family,
        };

        // 1. Block session-history atomic write so persistence fails cleanly on all platforms.
        TEST_FAIL_NEXT_HISTORY_WRITE.with(|cell| cell.set(true));

        model.outage.store(true, Ordering::SeqCst);
        let resume_req = TurnRequest::new("sess-durability", "");
        let failed = daemon.resume_with_cancel_arc_detailed(
            &resume_req,
            &answer,
            model.clone(),
            CancelToken::new(),
        );
        assert!(
            !failed.checkpoint_retired,
            "checkpoint must not be retired when history persistence fails"
        );
        assert_eq!(
            failed.disposition,
            Some(ApprovalDisposition::InterruptedUnknown)
        );
        assert!(matches!(failed.result, Err(DaemonError::History { .. })));
        let retained = shared
            .arc
            .get(&cp_id)
            .unwrap()
            .expect("checkpoint and interrupted recovery evidence remain in SQLite");
        assert!(matches!(
            retained.stage,
            ApprovalStage::Executed {
                approved: true,
                interrupted: true,
                ..
            }
        ));

        // 2. Restore writability; post-recovery model call still hits an outage.
        // History now persists the interrupted ToolResult and daemon propagates InterruptedUnknown.
        let outage_outcome =
            daemon.resume_with_cancel_arc_detailed(&resume_req, &answer, model, CancelToken::new());
        assert!(outage_outcome.checkpoint_retired);
        assert_eq!(
            outage_outcome.disposition,
            Some(ApprovalDisposition::InterruptedUnknown)
        );
        assert!(matches!(
            outage_outcome.result,
            Err(DaemonError::Turn(TurnError::Model(
                ModelError::Unavailable(_)
            )))
        ));
        assert!(shared.arc.get(&cp_id).unwrap().is_none());
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let saved_history = daemon.load_history("sess-durability").unwrap();
        assert!(saved_history.iter().any(|m| {
            m.role == Role::User
                && m.content.iter().any(|b| {
                    matches!(
                        b,
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error: true,
                            ..
                        } if tool_use_id == "call-deploy" && content.contains("interrupted")
                    )
                })
        }));
    }

    /// Approves a `deploy`, has that turn panic, and answers the replay the sense then makes.
    /// Returns how the replay settled the approval, and how often the tool ran.
    fn replay_after_a_panic(tool_panics: bool) -> (Option<ApprovalDisposition>, usize) {
        struct Panics(DeployOnceTool, bool);
        impl ToolExecutor for Panics {
            fn descriptors(&self) -> Vec<ToolDescriptor> {
                self.0.descriptors()
            }
            fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
                let ran = self.0.execute(call, ctx);
                assert!(!self.1, "it blew up");
                ran
            }
        }
        struct Model(SuspendThenOutageModel, AtomicBool);
        impl ModelExecutor for Model {
            fn complete(
                &self,
                req: &ModelRequest,
                cancel: &CancelToken,
            ) -> std::result::Result<ModelStream, ModelError> {
                assert!(!self.1.swap(false, Ordering::SeqCst), "it blew up");
                self.0.complete(req, cancel)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let tool = Panics(DeployOnceTool(runs.clone()), tool_panics);
        let daemon = Daemon::open(make_test_bundle(dir.path()))
            .unwrap()
            .with_tools(Box::new(tool));
        let daemon = Arc::new(daemon);
        let calm = SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        };
        let model = Arc::new(Model(calm, AtomicBool::new(false)));
        let mut req = TurnRequest::new("sess-panic", "ship v9");
        req.trust = Trust::Family;
        let asked = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        let approval = asked.approval.expect("approval payload");
        let decision = ouro_sense_host::runner::ApprovalDecision {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
            sender: None,
            group: None,
            reply_to: None,
        };
        let lane = LaneName::Outward;
        let runner = DaemonTurnRunner::new(daemon.clone(), model.clone(), lane);
        let resume = || {
            use ouro_sense_host::runner::TurnRunner;
            runner.resume_with_disposition("sess-panic", &decision, &CancelToken::new())
        };
        model.1.store(!tool_panics, Ordering::SeqCst);
        let ouro_sense_host::runner::TurnReply::Failed {
            retryable, detail, ..
        } = resume().reply
        else {
            panic!("the turn panicked");
        };
        assert!(retryable && detail.contains("it blew up"), "{detail}");
        assert!(!daemon.is_session_busy("sess-panic"));

        let replayed = resume();
        assert!(replayed.checkpoint_retired);
        let arc = daemon.arc_store().unwrap();
        assert!(arc.get(&decision.checkpoint_id).unwrap().is_none());
        (replayed.disposition, runs.load(Ordering::SeqCst))
    }

    #[test]
    fn a_turn_that_panics_after_its_approved_tool_ran_is_replayed_without_running_it_again() {
        let executed = (Some(ApprovalDisposition::Executed), 1);
        assert_eq!(replay_after_a_panic(false), executed);
    }

    #[test]
    fn an_approved_tool_that_panics_is_not_run_again_and_its_outcome_is_unknown() {
        let unknown = (Some(ApprovalDisposition::InterruptedUnknown), 1);
        assert_eq!(replay_after_a_panic(true), unknown);
    }

    #[test]
    fn daemon_fenced_history_commit_prevents_stalled_writer_from_overwriting_winner_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(ManualClock::new(2_000_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(clock)
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        let session = "sess-fenced-overwrite";
        let mut req = TurnRequest::new(session, "ship v10");
        req.trust = Trust::Family;
        let suspended = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        assert_eq!(suspended.status, "awaiting_approval");
        let approval = suspended.approval.expect("approval payload");
        let cp_id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let digest = approval["digest"].as_str().unwrap().to_string();

        // Seed an unowned Executed checkpoint (Process 1 will take ownership and attempt to commit
        // its stale history, pausing right BEFORE `ArcStore::commit_history_if_owned`).
        let shared = daemon.ensure_state().unwrap();
        let mut cp = shared.arc.get(&cp_id).unwrap().unwrap();
        cp.stage = ApprovalStage::executed_unowned(
            true,
            vec![ContentBlock::tool_result(
                "call-deploy",
                "stale-p1-result",
                false,
            )],
            false,
            Some(ApprovalDisposition::Executed),
        );
        shared.arc.put(&cp).unwrap();

        let history_path = daemon.history_path(session);
        let base_history = read_session_history(&history_path).unwrap();
        assert_eq!(base_history.len(), 2);

        let mut winner_history = base_history;
        winner_history.push(Message::user(vec![ContentBlock::tool_result(
            "call-deploy",
            "winner-p2-result",
            false,
        )]));
        let winner_history_for_hook = winner_history.clone();
        let root_for_hook = root.clone();
        let cp_id_for_hook = cp_id.clone();
        let history_path_for_hook = history_path.clone();

        // Process 1 passes `commit_step`'s pre-check and pauses RIGHT BEFORE the SQLite-fenced
        // write boundary. Process 2 opens a SECOND SQLite connection, takes over ownership of `cp`,
        // and publishes Process 2's newer history (`[user, assistant, winner_result]`).
        TEST_BEFORE_FENCED_HISTORY_COMMIT.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |sess: &str| {
                let store_p2 = ArcStore::open_bundle(&root_for_hook).unwrap();
                let current = store_p2
                    .get_with_generation(&cp_id_for_hook)
                    .unwrap()
                    .expect("checkpoint exists when Process 1 pauses before fenced commit");
                let mut p2_cp = current.checkpoint;
                p2_cp.stage = ApprovalStage::executed(
                    true,
                    vec![ContentBlock::tool_result(
                        "call-deploy",
                        "winner-p2-result",
                        false,
                    )],
                    false,
                    Some(ApprovalDisposition::Executed),
                    88_888,
                    "remote-winner-host",
                    "claim-winner-p2",
                    9_999_999,
                );
                assert!(
                    store_p2
                        .compare_and_swap(current.generation, &p2_cp)
                        .unwrap(),
                    "Process 2 must take over ownership on a second SQLite connection"
                );
                let winner_json = serde_json::to_string(&winner_history_for_hook).unwrap();
                let current_hist_gen = store_p2
                    .session_history_blob_with_generation(sess)
                    .unwrap()
                    .expect("suspended turn already wrote SQLite history")
                    .generation;
                assert_eq!(
                    store_p2
                        .commit_history_if_owned(
                            sess,
                            &winner_json,
                            current_hist_gen,
                            &[(cp_id_for_hook.as_str(), "claim-winner-p2")],
                            |raw| write_session_history_raw(&history_path_for_hook, raw),
                        )
                        .unwrap(),
                    FencedHistoryCommit::Committed {
                        generation: current_hist_gen + 1,
                    },
                    "Process 2's fenced commit must succeed"
                );
            }));
        });

        let answer = ApprovalAnswer {
            checkpoint_id: cp_id.clone(),
            digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let resume_req = TurnRequest::new(session, "");
        let p1_outcome =
            daemon.resume_with_cancel_arc_detailed(&resume_req, &answer, model, CancelToken::new());
        assert!(
            matches!(
                p1_outcome.result,
                Err(DaemonError::Turn(TurnError::Approval(
                    ouro_core::policy::ApprovalError::AlreadyClaimed(ref id)
                ))) if id == &cp_id
            ),
            "stalled Process 1 must fail closed with AlreadyClaimed at the SQLite write boundary, got {:?}",
            p1_outcome.result
        );
        assert!(!p1_outcome.checkpoint_retired);
        assert_eq!(p1_outcome.disposition, None);

        // Verify BOTH the on-disk session history file AND SQLite STILL contain Process 2's exact
        // newer history untouched (zero bytes overwritten by stalled Process 1).
        let disk_history = read_session_history(&history_path).unwrap();
        assert_eq!(
            disk_history, winner_history,
            "on-disk session history file must retain Process 2's exact newer history untouched"
        );
        let sqlite_blob = shared
            .arc
            .session_history_blob(session)
            .unwrap()
            .expect("SQLite runtime_blobs must hold Process 2's history");
        let sqlite_history: Vec<Message> = serde_json::from_str(&sqlite_blob).unwrap();
        assert_eq!(
            sqlite_history, winner_history,
            "SQLite runtime_blobs must retain Process 2's exact newer history untouched"
        );
        let cp_after = shared.arc.get(&cp_id).unwrap().unwrap();
        assert_eq!(cp_after.active_claim_id(), Some("claim-winner-p2"));
    }

    #[test]
    fn daemon_load_history_and_resume_trust_authoritative_sqlite_over_divergent_disk_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(ManualClock::new(3_000_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(clock)
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        let session = "sess-sqlite-authoritative";
        let mut req = TurnRequest::new(session, "ship v11");
        req.trust = Trust::Family;
        let suspended = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        assert_eq!(suspended.status, "awaiting_approval");
        let approval = suspended.approval.expect("approval payload");
        let cp_id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let digest = approval["digest"].as_str().unwrap().to_string();

        // Seed an unowned Executed checkpoint and authoritative committed history `H_committed`
        // in SQLite (containing `[user, assistant(tool_use), user(tool_result)]`, NO final
        // assistant reply yet).
        let shared = daemon.ensure_state().unwrap();
        let tool_results = vec![ContentBlock::tool_result("call-deploy", "deployed", false)];
        let mut cp = shared.arc.get(&cp_id).unwrap().unwrap();
        cp.stage = ApprovalStage::executed_unowned(
            true,
            tool_results.clone(),
            false,
            Some(ApprovalDisposition::Executed),
        );
        shared.arc.put(&cp).unwrap();

        let loaded_committed = daemon.load_history_with_generation(session).unwrap();
        let mut h_committed = loaded_committed.messages;
        h_committed.push(Message::user(tool_results));
        daemon
            .save_history_cas(session, &h_committed, loaded_committed.generation, None)
            .unwrap();

        // Overwrite the on-disk JSON mirror with a divergent UNCOMMITTED history containing a
        // fabricated completed assistant reply (simulating a stale mirror or rename-before-commit
        // crash that would otherwise trick `turn.rs` into retiring `Executed` from uncommitted text).
        let mut h_uncommitted = h_committed.clone();
        h_uncommitted.push(Message::assistant_text("uncommitted-stale-disk-reply"));
        let history_path = daemon.history_path(session);
        write_session_history(&history_path, &h_uncommitted).unwrap();

        // 1. `load_history` MUST return `H_committed` from authoritative SQLite, NEVER `H_uncommitted`.
        let loaded = daemon.load_history(session).unwrap();
        assert_eq!(
            loaded, h_committed,
            "load_history must return authoritative SQLite history, never divergent disk JSON"
        );

        // 2. Resuming the Executed checkpoint MUST read `H_committed` from SQLite and invoke the
        //    real model (`"done"`), NOT retire early with `"uncommitted-stale-disk-reply"`.
        let answer = ApprovalAnswer {
            checkpoint_id: cp_id.clone(),
            digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let mut resume_req = TurnRequest::new(session, "");
        resume_req.trust = Trust::Family;
        let outcome =
            daemon.resume_with_cancel_arc_detailed(&resume_req, &answer, model, CancelToken::new());
        assert!(outcome.checkpoint_retired);
        assert_eq!(outcome.disposition, Some(ApprovalDisposition::Executed));
        let report = outcome
            .result
            .expect("resume succeeds using SQLite history");
        assert_eq!(report.status, "completed");
        assert_eq!(
            report.text, "done",
            "resume must run real continuation from authoritative SQLite, never return uncommitted disk reply"
        );
        assert!(shared.arc.get(&cp_id).unwrap().is_none());

        // Final authoritative SQLite history AND refreshed disk mirror now match `"done"`.
        let final_history = daemon.load_history(session).unwrap();
        assert_eq!(final_history.last().unwrap().text(), "done");
        assert_eq!(
            read_session_history(&history_path).unwrap(),
            final_history,
            "disk mirror is refreshed after authoritative SQLite commit"
        );
    }

    #[test]
    fn daemon_delayed_ordinary_save_with_stale_generation_never_overwrites_fenced_resume() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(4_000_000));
        let daemon_a = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock))
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let model_a = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        let session = "sess-delayed-ordinary-stale";
        let root_for_hook = root.clone();
        let runs_for_hook = Arc::clone(&runs);
        let clock_for_hook = Arc::clone(&clock);

        // Step observer saves pending-approval history at generation 0 -> 1. Right BEFORE the
        // delayed post-`turn_end` ordinary save fires with stale `expected_generation = 1`, a
        // second daemon process approves and resumes the checkpoint through Gen 2 (tool result)
        // and Gen 3 (completed `"done"` reply) and retires the checkpoint.
        TEST_BEFORE_ORDINARY_HISTORY_SAVE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |sess: &str, expected_gen: u64| {
                if expected_gen == 0 {
                    return true;
                }
                assert_eq!(expected_gen, 1);
                let daemon_b = Daemon::open(&root_for_hook)
                    .unwrap()
                    .with_clock(Arc::clone(&clock_for_hook))
                    .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs_for_hook))));
                let model_b = Arc::new(SuspendThenOutageModel {
                    outage: AtomicBool::new(false),
                });
                let shared_b = daemon_b.ensure_state().unwrap();
                let cps = shared_b.arc.list_session(sess).unwrap();
                assert_eq!(cps.len(), 1);
                let cp = &cps[0];
                let answer = ApprovalAnswer {
                    checkpoint_id: cp.id.clone(),
                    digest: cp.digest.clone(),
                    approved: true,
                    actor_trust: Trust::Family,
                };
                let resume_req = TurnRequest::new(sess, "");
                let resumed = daemon_b.resume_with_cancel_arc_detailed(
                    &resume_req,
                    &answer,
                    model_b,
                    CancelToken::new(),
                );
                assert!(resumed.checkpoint_retired);
                assert_eq!(resumed.disposition, Some(ApprovalDisposition::Executed));
                let report = resumed.result.expect("process B approval resume succeeds");
                assert_eq!(report.status, "completed");
                assert_eq!(report.text, "done");
                false
            }));
        });

        let mut req = TurnRequest::new(session, "ship v12");
        req.trust = Trust::Family;
        let delayed_err = daemon_a
            .run_turn_unjournaled_arc(&req, model_a, CancelToken::new())
            .expect_err("delayed post-turn_end ordinary save with stale generation 1 MUST fail");
        assert!(
            matches!(&delayed_err, DaemonError::History { detail, .. } if detail.contains("stale session history generation 1")),
            "expected stale-generation DaemonError::History, got {delayed_err:?}"
        );
        assert!(
            daemon_a
                .telemetry()
                .iter()
                .any(|e| e.component == "daemon" && e.name == "history_save_stale_conflict"),
            "stale ordinary save conflict must emit daemon.history_save_stale_conflict telemetry"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(
            !outbound_record::has_pending_records(&root, session).unwrap(),
            "the history that won already holds the refused turn's one call"
        );

        let shared_a = daemon_a.ensure_state().unwrap();
        let stored = shared_a
            .arc
            .session_history_blob_with_generation(session)
            .unwrap()
            .expect("SQLite history exists at Gen 3");
        assert_eq!(stored.generation, 3);
        assert!(stored.authoritative);
        let sqlite_history: Vec<Message> = serde_json::from_str(&stored.body).unwrap();
        assert_eq!(sqlite_history.last().unwrap().text(), "done");
        assert!(sqlite_history.iter().any(|m| {
            m.role == Role::User
                && m.content.iter().any(|b| {
                    matches!(
                        b,
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error: false,
                            ..
                        } if tool_use_id == "call-deploy" && content == "deployed"
                    )
                })
        }));

        let history_path = daemon_a.history_path(session);
        let disk_history = read_session_history(&history_path).unwrap();
        assert_eq!(
            disk_history, sqlite_history,
            "on-disk JSON mirror must still hold the executed tool result and completed reply"
        );

        // Direct ordinary `save_history_cas` with stale generation 1 also fails closed without
        // mutating SQLite or disk JSON.
        let stale_pending = vec![Message::user_text("stale-overwrite")];
        let direct_err = daemon_a
            .save_history_cas(session, &stale_pending, 1, None)
            .expect_err("direct stale save_history_cas must fail");
        assert!(matches!(direct_err, DaemonError::History { .. }));
        assert_eq!(
            shared_a
                .arc
                .session_history_blob_with_generation(session)
                .unwrap()
                .unwrap()
                .generation,
            3
        );
        assert_eq!(read_session_history(&history_path).unwrap(), sqlite_history);
    }

    fn seed_legacy_unreconciled_session_history_sql(
        bundle_root: &Path,
        session: &str,
        history_json: &str,
    ) {
        let db_path = ouro_arc::bundle_db_path(bundle_root);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let key = format!("session_history:{session}");
        conn.execute(
            "INSERT INTO runtime_blobs (key, body, generation, authoritative) \
             VALUES (?1, ?2, 1, 0) \
             ON CONFLICT(key) DO UPDATE SET body = excluded.body, \
             generation = 1, authoritative = 0",
            rusqlite::params![key, history_json],
        )
        .unwrap();
    }

    #[test]
    fn daemon_reconciles_legacy_v5_sqlite_history_when_disk_or_sqlite_strictly_extends() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(5_000_000)));
        let shared = daemon.ensure_state().unwrap();

        // Case 1: Legacy v5 SQLite snapshot `[u1, a1]` + disk JSON `[u1, a1, u2, a2]`
        // (ordinary turns accumulated on disk after a v5 fenced resume).
        // `load_history` MUST promote `[u1, a1, u2, a2]` to `authoritative = true` in SQLite!
        let sess_disk_ahead = "sess-v5-disk-ahead";
        let sqlite_base = vec![Message::user_text("u1"), Message::assistant_text("a1")];
        let disk_extended = vec![
            Message::user_text("u1"),
            Message::assistant_text("a1"),
            Message::user_text("u2"),
            Message::assistant_text("a2"),
        ];
        seed_legacy_unreconciled_session_history_sql(
            &root,
            sess_disk_ahead,
            &serde_json::to_string(&sqlite_base).unwrap(),
        );
        let path_disk_ahead = daemon.history_path(sess_disk_ahead);
        write_session_history(&path_disk_ahead, &disk_extended).unwrap();

        let loaded_1 = daemon
            .load_history_with_generation(sess_disk_ahead)
            .unwrap();
        assert_eq!(loaded_1.messages, disk_extended);
        assert_eq!(loaded_1.generation, 2);
        let stored_1 = shared
            .arc
            .session_history_blob_with_generation(sess_disk_ahead)
            .unwrap()
            .unwrap();
        assert!(stored_1.authoritative);
        assert_eq!(stored_1.generation, 2);
        assert_eq!(
            serde_json::from_str::<Vec<Message>>(&stored_1.body).unwrap(),
            disk_extended
        );

        // Case 2: Legacy v5 SQLite snapshot `[u1, a1, tool_res]` + lagging disk JSON `[u1, a1]`.
        // `load_history` MUST promote `[u1, a1, tool_res]` to `authoritative = true` AND refresh
        // the lagging disk mirror!
        let sess_sqlite_ahead = "sess-v5-sqlite-ahead";
        let disk_lagging = vec![Message::user_text("u1"), Message::assistant_text("a1")];
        let sqlite_extended = vec![
            Message::user_text("u1"),
            Message::assistant_text("a1"),
            Message::user(vec![ContentBlock::tool_result("call-1", "tool-res", false)]),
        ];
        seed_legacy_unreconciled_session_history_sql(
            &root,
            sess_sqlite_ahead,
            &serde_json::to_string(&sqlite_extended).unwrap(),
        );
        let path_sqlite_ahead = daemon.history_path(sess_sqlite_ahead);
        write_session_history(&path_sqlite_ahead, &disk_lagging).unwrap();

        let loaded_2 = daemon
            .load_history_with_generation(sess_sqlite_ahead)
            .unwrap();
        assert_eq!(loaded_2.messages, sqlite_extended);
        assert_eq!(loaded_2.generation, 2);
        let stored_2 = shared
            .arc
            .session_history_blob_with_generation(sess_sqlite_ahead)
            .unwrap()
            .unwrap();
        assert!(stored_2.authoritative);
        assert_eq!(stored_2.generation, 2);
        assert_eq!(
            read_session_history(&path_sqlite_ahead).unwrap(),
            sqlite_extended,
            "lagging disk mirror must be refreshed after SQLite promotion"
        );

        // Case 4: Once `authoritative = true` (after reconciliation), overwriting the disk JSON
        // mirror with divergent uncommitted messages MUST still be ignored!
        let divergent_uncommitted = vec![
            Message::user_text("u1"),
            Message::assistant_text("divergent-uncommitted-disk-override"),
        ];
        write_session_history(&path_disk_ahead, &divergent_uncommitted).unwrap();
        assert_eq!(
            daemon.load_history(sess_disk_ahead).unwrap(),
            disk_extended,
            "authoritative SQLite row must ignore divergent disk mirror overwrites"
        );
    }

    #[test]
    fn daemon_fails_closed_on_divergent_legacy_v5_sqlite_and_disk_history_without_retiring_checkpoint()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(6_000_000)))
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        let session = "sess-v5-divergent";
        let mut req = TurnRequest::new(session, "ship v13");
        req.trust = Trust::Family;
        let suspended = daemon
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        assert_eq!(suspended.status, "awaiting_approval");
        let approval = suspended.approval.expect("approval payload");
        let cp_id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let digest = approval["digest"].as_str().unwrap().to_string();

        // Mark checkpoint Executed (simulating an in-flight checkpoint across upgrade).
        let shared = daemon.ensure_state().unwrap();
        let mut cp = shared.arc.get(&cp_id).unwrap().unwrap();
        cp.stage = ApprovalStage::executed_unowned(
            true,
            vec![ContentBlock::tool_result("call-deploy", "deployed", false)],
            false,
            Some(ApprovalDisposition::Executed),
        );
        shared.arc.put(&cp).unwrap();

        // Seed divergent legacy v5 SQLite snapshot `[u1, a1_sqlite]` vs disk JSON `[u1, a1_disk]`.
        let sqlite_divergent = vec![
            Message::user_text("u1"),
            Message::assistant_text("a1_sqlite"),
        ];
        let disk_divergent = vec![Message::user_text("u1"), Message::assistant_text("a1_disk")];
        let sqlite_divergent_json = serde_json::to_string(&sqlite_divergent).unwrap();
        seed_legacy_unreconciled_session_history_sql(&root, session, &sqlite_divergent_json);
        let history_path = daemon.history_path(session);
        write_session_history(&history_path, &disk_divergent).unwrap();

        // 1. `load_history` MUST fail closed with `DaemonError::History`.
        let load_err = daemon
            .load_history(session)
            .expect_err("divergent legacy SQLite vs disk history MUST fail closed");
        assert!(
            matches!(&load_err, DaemonError::History { detail, .. } if detail.contains("divergent")),
            "expected divergent DaemonError::History, got {load_err:?}"
        );

        // 2. Resuming the Executed checkpoint MUST ALSO fail closed without retiring it!
        let answer = ApprovalAnswer {
            checkpoint_id: cp_id.clone(),
            digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let resume_req = TurnRequest::new(session, "");
        let outcome =
            daemon.resume_with_cancel_arc_detailed(&resume_req, &answer, model, CancelToken::new());
        assert!(!outcome.checkpoint_retired);
        assert_eq!(outcome.disposition, None);
        assert!(
            matches!(&outcome.result, Err(DaemonError::History { detail, .. }) if detail.contains("divergent")),
            "resume MUST fail closed on divergent legacy history, got {:?}",
            outcome.result
        );

        // 3. Both SQLite (`authoritative = false`), disk JSON, and the Executed checkpoint remain
        //    completely untouched!
        let still_legacy = shared
            .arc
            .session_history_blob_with_generation(session)
            .unwrap()
            .expect("legacy SQLite row remains intact");
        assert!(!still_legacy.authoritative);
        assert_eq!(still_legacy.generation, 1);
        assert_eq!(still_legacy.body, sqlite_divergent_json);
        assert_eq!(read_session_history(&history_path).unwrap(), disk_divergent);
        assert!(
            shared.arc.get(&cp_id).unwrap().is_some(),
            "Executed checkpoint must NOT be retired on divergent legacy history"
        );
    }

    #[test]
    fn daemon_outbound_drain_retains_pending_when_arc_store_unavailable_and_commits_via_cas_once_healthy()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let session = "teams:daemon-outage";
        let history_path = session_history_path(&root, session);
        let initial = vec![Message::user_text("hey"), Message::assistant_text("hi")];
        write_session_history(&history_path, &initial).unwrap();

        // Replace `state/ouro.db` with a directory so `Daemon::ensure_state` fails to open SQLite.
        let db_path = ouro_arc::bundle_db_path(&root);
        std::fs::create_dir_all(&db_path).unwrap();

        // Stage a pending outbound record on disk directly as `OutboundRecorder` does on send.
        let pending_dir = root
            .join("state")
            .join("outbound-records")
            .join(sanitize(session));
        std::fs::create_dir_all(&pending_dir).unwrap();
        std::fs::write(
            pending_dir.join("pending-1.json"),
            serde_json::to_string(&json!({
                "session": session,
                "delivery_id": "deliv-outage-1",
                "via": "the Control API",
                "text": "reminder sent during outage",
                "sent_at_ms": 1000
            }))
            .unwrap(),
        )
        .unwrap();

        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(7_000_000)));
        // Attempting to drain while `ArcStore` cannot open MUST retain the pending file, MUST NOT
        // overwrite disk JSON, and MUST emit `outbound_record_failed`.
        daemon.drain_outbound_records(session);
        assert!(outbound_record::has_pending_records(&root, session).unwrap());
        assert_eq!(read_session_history(&history_path).unwrap(), initial);
        assert!(
            daemon
                .telemetry()
                .iter()
                .any(|ev| ev.name == "outbound_record_failed"),
            "store-open outage must emit outbound_record_failed"
        );

        // Once `state/ouro.db` is healthy, `drain_outbound_records` opens `ArcStore` cleanly and
        // commits the retained pending record via SQLite CAS with `proactive_outbound = true`.
        std::fs::remove_dir_all(&db_path).unwrap();
        daemon.drain_outbound_records(session);
        assert!(!outbound_record::has_pending_records(&root, session).unwrap());
        let shared = daemon.ensure_state().unwrap();
        let stored = shared
            .arc
            .session_history_blob_with_generation(session)
            .unwrap()
            .expect("outbound drain must commit authoritatively to SQLite");
        assert!(stored.authoritative);
        assert_eq!(stored.generation, 1);
        let msgs: Vec<Message> = serde_json::from_str(&stored.body).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[2].text(),
            "[you sent this via the Control API] reminder sent during outage"
        );
        assert!(msgs[2].proactive_outbound);
    }

    #[test]
    fn daemon_cross_process_outbound_drain_defers_during_executed_approval_and_commits_after_resume()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        let runs = Arc::new(AtomicUsize::new(0));
        let daemon_a = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(8_000_000)))
            .with_tools(Box::new(DeployOnceTool(Arc::clone(&runs))));
        let daemon_b = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::new(ManualClock::new(8_000_100)));
        let model = Arc::new(SuspendThenOutageModel {
            outage: AtomicBool::new(false),
        });

        // 1. Daemon A suspends on an approval (Gen 1) and enters Executed with tool result at Gen 2
        //    (simulating post-tool model outage before the genuine approval reply commits).
        let session = "teams:approval-outbound-e2e";
        let mut req = TurnRequest::new(session, "ship prod");
        req.trust = Trust::Family;
        let suspended = daemon_a
            .run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new())
            .unwrap();
        assert_eq!(suspended.status, "awaiting_approval");
        let approval = suspended.approval.expect("approval payload");
        let cp_id = approval["checkpoint_id"].as_str().unwrap().to_string();
        let digest = approval["digest"].as_str().unwrap().to_string();

        let shared_a = daemon_a.ensure_state().unwrap();
        let mut cp = shared_a.arc.get(&cp_id).unwrap().unwrap();
        let tool_res = ContentBlock::tool_result("call-deploy", "deployed-ok", false);
        cp.stage = ApprovalStage::executed_unowned(
            true,
            vec![tool_res.clone()],
            false,
            Some(ApprovalDisposition::Executed),
        );
        shared_a.arc.put(&cp).unwrap();

        let loaded = daemon_a.load_history_with_generation(session).unwrap();
        let mut tool_result_history = loaded.messages;
        tool_result_history.push(Message::user(vec![tool_res]));
        let tool_res_gen = daemon_a
            .save_history_cas(session, &tool_result_history, loaded.generation, None)
            .unwrap();
        assert_eq!(tool_res_gen, loaded.generation + 1);

        // 2. Daemon B attempts to drain a proactive outbound record for `session` while the
        //    Executed checkpoint is still active: MUST defer without advancing SQLite!
        let pending_dir = root
            .join("state")
            .join("outbound-records")
            .join(sanitize(session));
        std::fs::create_dir_all(&pending_dir).unwrap();
        std::fs::write(
            pending_dir.join("proactive-during-approval.json"),
            serde_json::to_string(&json!({
                "session": session,
                "delivery_id": "proactive-during-approval",
                "via": "send_message",
                "text": "status ping",
                "sent_at_ms": 8_000_100
            }))
            .unwrap(),
        )
        .unwrap();
        daemon_b.drain_outbound_records(session);
        assert!(
            outbound_record::has_pending_records(&root, session).unwrap(),
            "pending proactive record must stay deferred while Executed approval checkpoint is active"
        );
        let still_tool_res = shared_a
            .arc
            .session_history_blob_with_generation(session)
            .unwrap()
            .unwrap();
        assert_eq!(still_tool_res.generation, tool_res_gen);

        // 3. Daemon A resumes the Executed approval: commits the genuine approval reply (+1),
        //    retires the checkpoint, AND drains the deferred proactive outbound record (+2)!
        let answer = ApprovalAnswer {
            checkpoint_id: cp_id.clone(),
            digest,
            approved: true,
            actor_trust: Trust::Family,
        };
        let mut resume_req = TurnRequest::new(session, "");
        resume_req.trust = Trust::Family;
        let resumed = daemon_a.resume_with_cancel_arc_detailed(
            &resume_req,
            &answer,
            model,
            CancelToken::new(),
        );
        assert!(resumed.checkpoint_retired, "{:?}", resumed.result);
        let report = resumed.result.unwrap();
        assert_eq!(report.text, "done");
        assert!(shared_a.arc.get(&cp_id).unwrap().is_none());
        assert!(!outbound_record::has_pending_records(&root, session).unwrap());

        let final_stored = shared_a
            .arc
            .session_history_blob_with_generation(session)
            .unwrap()
            .unwrap();
        assert_eq!(final_stored.generation, tool_res_gen + 2);
        let final_msgs: Vec<Message> = serde_json::from_str(&final_stored.body).unwrap();
        assert_eq!(final_msgs.len(), 5);
        assert_eq!(final_msgs[3].text(), "done");
        assert!(!final_msgs[3].proactive_outbound);
        assert_eq!(
            final_msgs[4].text(),
            "[you sent this via send_message] status ping"
        );
        assert!(final_msgs[4].proactive_outbound);
    }

    #[test]
    fn concurrent_cold_ensure_state_and_readonly_open_share_one_store_with_synced_habits() {
        use std::sync::Barrier;

        const THREADS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let root = make_test_bundle(dir.path());
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::write(
            root.join("habits/pulse.md"),
            "---\ntitle: Pulse\ncadence: 30m\nstatus: active\nlastRun: 2026-12-10T08:00:00Z\n---\nCheck pulse.\n",
        )
        .unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let barrier = Arc::new(Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for idx in 0..THREADS {
            let daemon = Arc::clone(&daemon);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                if idx % 2 == 0 {
                    assert!(!daemon.is_paused());
                }
                let shared = Arc::clone(daemon.ensure_state().unwrap());
                let habits = shared.arc.list(ouro_arc::KIND_HABITS).unwrap();
                assert!(
                    habits.iter().any(|r| r.id == "pulse"),
                    "initial habits must already be synced when ensure_state returns"
                );
                shared
            }));
        }
        let states: Vec<Arc<SharedState>> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        for other in &states[1..] {
            assert!(
                Arc::ptr_eq(&states[0], other),
                "all concurrent callers must share one initialized SharedState and ArcStore"
            );
        }
    }
}

#[cfg(test)]
mod imessage_verdict_tests {
    use super::*;
    use ouro_arc::MomentKind::{NotSent, Sent, Unconfirmed};

    #[test]
    fn a_verdict_is_on_record_only_once_an_opening_tells_how_the_send_ended() {
        let redactor = SecretRedactor::default();
        let mut send = ouro_arc::Moment {
            at_ms: 1_798_700_000_000,
            kind: Unconfirmed,
            key: "send-1".into(),
            text: "Map attached.".into(),
            message_id: None,
            session: "imessage:chat".into(),
            sender: None,
        };
        let opening = |send: &ouro_arc::Moment| {
            let at = format_utc_iso8601(send.at_ms);
            let line = format!("[Outgoing iMessage at {at}: {}] Hi", imessage_status(send));
            attach_turn_context(&Message::user_text("Hello"), &line)
        };
        let on_record = |history: &[Message], send: &ouro_arc::Moment| {
            let told: Vec<&str> = history.iter().filter_map(turn_context_of).collect();
            verdict_on_record(&told, send, &redactor)
        };
        let mut history = vec![opening(&send)];
        assert!(on_record(&history, &send));

        for (kind, id) in [(Sent, Some("message-2")), (NotSent, None)] {
            (send.kind, send.message_id) = (kind, id.map(Into::into));
            assert!(!on_record(&history, &send), "{kind:?}");
            history.push(opening(&send));
            assert!(on_record(&history, &send), "{kind:?}");
        }
    }

    #[test]
    fn a_guest_hears_which_parts_arrived_and_not_the_files_name() {
        let told = "Accepted: file 1. Unconfirmed: file 2. attachment `SECRET.png` failed\nHi";
        let parts = parts_in(told).unwrap();
        assert_eq!(parts, "Accepted: file 1. Unconfirmed: file 2.\n");
        assert_eq!(parts_in("[SECRET.png]\nHi"), None);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod waiting_tests {
    use super::*;
    use ouro_core::exec::ManualClock;
    use ouro_core::telemetry::MemorySink;
    use ouro_sense_host::identity::GroupChat;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    fn dm(sense: &str) -> TurnRequest {
        let mut req = TurnRequest::new(&format!("{sense}:chat-1"), "hi");
        req.sender_name = Some(" Ari ".into());
        req.reply_to = Some(ReplyTo {
            sense: sense.into(),
            conversation_id: "chat-1".into(),
            message_id: None,
            in_reply_to: None,
        });
        req
    }

    #[test]
    fn a_recovered_caption_only_receipt_keeps_the_warning_and_counts_no_files_in_chat() {
        let input = json!({"sense":"a2a","conversation_id":"chat-1","text":"Hi","attachments":["private.png"]});
        let receipt = json!({"external_message_id":"a2a-text-only:relay:key","delivered_at":42});
        let answer = crate::hands::tools::said_receipt(&input, &receipt);
        let replay: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(replay["attachments"], json!([]));
        assert!(
            replay["attachment_error"]
                .as_str()
                .unwrap()
                .contains("text")
        );
        let turn = [
            Message::assistant(vec![ContentBlock::tool_use("id", "send_message", input)]),
            Message::user(vec![ContentBlock::tool_result("id", answer, false)]),
        ];
        assert_eq!(sent_to(&turn, &dm("a2a").reply_to.unwrap()), ["Hi"]);
    }

    #[test]
    fn a_one_to_one_chat_turn_shows_who_is_waiting() {
        let w = waiting(&dm("teams"), 7).unwrap();
        assert_eq!(
            (
                w.who.as_deref(),
                w.wait.since_ms,
                w.conversation_id.as_str()
            ),
            (Some("Ari"), 7, "chat-1")
        );
        assert!(w.streams);
        assert!(!waiting(&dm("imessage"), 0).unwrap().streams);
        assert!(waiting(&dm("ahp"), 0).unwrap().streams);
        assert_eq!(w.word_within, Some(WORD_WITHIN));
        // A caller hears nothing written.
        assert_eq!(waiting(&dm("voice"), 0).unwrap().word_within, None);
        assert_eq!(w.thread, None);
        let mut threaded = dm("imessage");
        threaded.reply_to.as_mut().unwrap().in_reply_to = Some("m-7".into());
        let w = waiting(&threaded, 0).unwrap();
        assert_eq!(w.thread.as_deref(), Some("m-7"));
        let mut unnamed = dm("telegram");
        unnamed.sender_name = None;
        assert_eq!(
            waiting(&unnamed, 0).unwrap().who.as_deref(),
            Some("The person")
        );
    }

    #[test]
    fn mail_a2a_groups_strangers_and_turns_with_no_chat_show_no_one() {
        for sense in ["mail", "a2a", "cli"] {
            assert!(waiting(&dm(sense), 0).unwrap().who.is_none(), "{sense}");
        }
        let mut group = dm("teams");
        group.group = Some(GroupChat {
            name: None,
            participants: Vec::new(),
        });
        assert!(waiting(&group, 0).unwrap().who.is_none());
        let mut stranger = dm("teams");
        stranger.trust = Trust::Acquaintance;
        assert!(waiting(&stranger, 0).unwrap().who.is_none());
        assert!(waiting(&TurnRequest::new("s", "hi"), 0).is_none());
        assert!(!seen_as_written(&group) && !seen_as_written(&stranger));
    }

    /// Says nothing to the first request until the word beside it has been answered, which its
    /// provider first finds too long.
    #[derive(Default)]
    struct SilentFirst {
        asked: AtomicUsize,
        answered: AtomicBool,
    }

    impl ModelExecutor for SilentFirst {
        fn complete(
            &self,
            request: &ModelRequest,
            _: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            let asked = self.asked.fetch_add(1, SeqCst);
            if request.beside_another && asked == 1 {
                return Err(ModelError::ContextOverflow("prompt is too long".into()));
            }
            if !request.beside_another {
                crate::patience::until("the word is answered", || self.answered.load(SeqCst));
            }
            Ok(Box::new(
                [Ok(ModelEvent::TextDelta("At 4.".into()))].into_iter(),
            ))
        }
    }

    #[test]
    fn a_word_isnt_held_up_by_the_request_it_goes_out_beside_and_its_cut_stays() {
        let (model, sink) = (SilentFirst::default(), MemorySink::default());
        let (clock, dir) = (ManualClock::new(0), tempfile::tempdir().unwrap());
        let media =
            SessionMediaExecutor::new(&model, dir.path(), &sink, &clock, Default::default());
        let long = "the timetable ".repeat(2_000);
        let history = vec![
            Message::user_text(long.clone()),
            Message::assistant(vec![ContentBlock::text(long)]),
            Message::user_text("When is my train?"),
        ];
        let guard = TurnGuard {
            start: 2,
            attempts: Vec::new(),
            evidence_first: false,
        };
        let sends = outbound_record::TakenSends::of(&history);
        let budget = context_budget("o3", None, &Default::default());
        let looped = TrimmingExecutor::new(
            &media,
            budget,
            "chat-1",
            &sink,
            &clock,
            guard,
            (Trust::Friend, None, sends),
        );
        let first = ModelRequest::new("outward", "synthetic", history);
        let mut word = first.clone();
        word.beside_another = true;
        let turn = CancelToken::new();
        std::thread::scope(|requests| {
            let running = requests.spawn(|| looped.complete(&first, &turn).map(drop));
            crate::patience::until("the first is asked", || model.asked.load(SeqCst) == 1);
            looped.complete(&word, &turn).map(drop).unwrap();
            assert!(looped.dropped() > 0);
            model.answered.store(true, SeqCst);
            running.join().unwrap().unwrap();
        });
        assert!(looped.dropped() > 0);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod lane_sampler_tests {
    use super::*;

    #[test]
    fn a_model_the_owner_changes_is_the_next_one_asked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("synthetic.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            r#"{"name":"synthetic","outward":{"provider":"synthetic","model":"outward-1"},"inner":{"provider":"synthetic","model":"inner-1"}}"#,
        )
        .unwrap();
        let mut agent = Bundle::load(&root).unwrap().agent;
        let live =
            |agent: &ouro_mind::AgentConfig| Arc::new(providers::LiveLanes::new(agent.clone()));
        let lanes = Arc::new(Mutex::new(live(&agent)));
        let sampler = lane_sampler(
            &lanes,
            &Arc::new(Mutex::new(None)),
            &BackgroundLedger::default(),
            Arc::new(ouro_core::telemetry::NullSink),
        );
        assert_eq!(sampler.model(), "inner-1");
        agent.inner.model = Some("inner-2".into());
        *lanes.lock().unwrap() = live(&agent);
        assert_eq!(sampler.model(), "inner-2");
        agent.inner.model = None;
        *lanes.lock().unwrap() = live(&agent);
        assert_eq!(sampler.model(), "outward-1");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod skill_usage_tests {
    use super::*;

    #[test]
    fn every_turn_counts_the_skills_it_loads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("synthetic.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            r#"{"name":"synthetic","humanFacing":{"provider":"synthetic","model":"synthetic-1"},"agentFacing":{"provider":"synthetic","model":"synthetic-1"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
        let daemon = Daemon::open(&root).unwrap();
        let shared = daemon.ensure_state().unwrap();
        // No skill was edited since boot: the turn's tools still count skill loads.
        let tools = daemon.live_tools(shared);
        let ctx = ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "s1".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let load = |name: &str| ouro_core::ToolCall {
            id: "c1".into(),
            name: "load_skill".into(),
            input: serde_json::json!({"name": name}),
        };
        assert!(!tools.execute(&load("skill-management"), &ctx).is_error);
        assert!(tools.execute(&load("no-such-skill"), &ctx).is_error);
        let report =
            surface_usage::usage_report(&shared.arc, daemon.clock().now_ms(), 1, &[]).unwrap();
        let used = |name: &str| {
            report
                .iter()
                .find(|u| u.kind == "skill" && u.name == name)
                .map(|u| (u.calls, u.errors))
        };
        assert_eq!(used("skill-management"), Some((1, 0)));
        assert_eq!(used("unknown"), Some((1, 1)));
        assert_eq!(used("no-such-skill"), None);
    }

    #[test]
    fn the_agent_sees_which_plugin_is_missing_and_why() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a.ouro");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("agent.json"),
            r#"{"name":"a","plugins":["No Such"]}"#,
        )
        .unwrap();
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_desk(Some(dir.path().into()));
        for (tool, at) in [
            ("list_skills", "/plugin_problems/0"),
            ("sense_status", "/extensions/plugin_diagnostics/0"),
        ] {
            let call = ouro_core::ToolCall {
                id: "c1".into(),
                name: tool.into(),
                input: json!({}),
            };
            let out = daemon
                .run_tool_unattended("s1", Trust::Family, &call, None)
                .unwrap();
            let answer: Value = serde_json::from_str(&out.content).unwrap();
            let why = answer
                .pointer(at)
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert!(
                why.contains("`No Such` can't be a plugin's name"),
                "{answer}"
            );
            let told = daemon
                .run_tool_unattended("s1", Trust::Friend, &call, None)
                .unwrap();
            assert!(!told.is_error, "{}", told.content);
            assert!(!told.content.contains("No Such"), "{}", told.content);
        }
    }

    #[test]
    fn every_conversation_turn_counts_the_prompt_sections_it_renders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("synthetic.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            r#"{"name":"synthetic","humanFacing":{"provider":"synthetic","model":"synthetic-1"},"agentFacing":{"provider":"synthetic","model":"synthetic-1"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
        let daemon = Daemon::open(&root).unwrap();
        let shared = daemon.ensure_state().unwrap();
        let _ = daemon.conversation_turn_config(&TurnRequest::new("s1", "hi"), "synthetic-1");
        let report =
            surface_usage::usage_report(&shared.arc, daemon.clock().now_ms(), 1, &[]).unwrap();
        let prompt = |name: &str| {
            report
                .iter()
                .find(|u| u.kind == "prompt" && u.name == name)
                .map(|u| (u.calls, u.mean_bytes))
        };
        assert_eq!(prompt("psyche-SOUL.md"), Some((1, Some(16))));
        assert_eq!(
            prompt("instructions"),
            Some((1, Some(instructions_for("", Trust::Friend).len() as u64)))
        );
        assert!(prompt("turn-context").is_some());
        let names: Vec<String> = daemon
            .prompt_sections(Trust::Friend)
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(
            names,
            [
                "psyche/SOUL.md",
                "instructions",
                "skills",
                "outside-words",
                "turn-context"
            ]
        );
        std::fs::write(root.join("psyche/TACIT.md"), "Mine alone.").unwrap();
        let daemon = Daemon::open(&root).unwrap();
        for (trust, told) in [(Trust::Friend, false), (Trust::Own, true)] {
            let sections = daemon.prompt_sections(trust);
            let named = sections.iter().any(|(name, _)| name == "psyche/TACIT.md");
            assert_eq!(named, told, "{trust:?}");
        }
    }
}

#[cfg(test)]
mod shared_orientation_tests {
    use super::{Daemon, GUESTS_PSYCHE, PSYCHE, STATIC_INSTRUCTIONS, TurnRequest};
    use ouro_core::Trust;
    use ouro_mind::LaneName;

    #[test]
    fn every_turn_but_a_guests_is_told_the_psyche_is_the_agents_to_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("agent.json"), r#"{"name":"pip"}"#).unwrap();
        let daemon = Daemon::open(dir.path()).unwrap();
        for trust in Trust::ALL {
            let mut turn = TurnRequest::new("s", "hi");
            turn.trust = trust;
            let system = daemon.conversation_turn_config(&turn, "m").system;
            let told = |text| system.iter().any(|block| block.text.contains(text));
            assert_eq!(told(PSYCHE), !trust.is_guest(), "{trust:?}");
            assert_eq!(told(GUESTS_PSYCHE), trust.is_guest(), "{trust:?}");
        }
    }

    #[test]
    fn a_turn_on_a_model_billed_by_use_is_told_who_pays() {
        use crate::credentials::{CredentialLookup, CredentialSource};
        let dir = tempfile::tempdir().unwrap();
        let agent = r#"{"name":"pip","outward":{"provider":"github-copilot","model":"m"},"inner":{"provider":"minimax","model":"MiniMax-M3"}}"#;
        std::fs::write(dir.path().join("agent.json"), agent).unwrap();
        let daemon = Daemon::open(dir.path()).unwrap();
        let told = |lane| {
            let mut turn = TurnRequest::new("s", "hi");
            turn.lane = lane;
            let evidence = daemon.volatile_context(&turn, 0);
            evidence.contains("Your model is billed by use: whoever's API key it runs on")
        };
        for (key, billed) in [("sk-api-made-up", true), ("sk-cp-made-up", false)] {
            let lookup = CredentialLookup {
                inline: Some((key.into(), CredentialSource::Memory)),
                ..CredentialLookup::default()
            };
            daemon.credentials.resolve("minimax", &lookup).unwrap();
            assert_eq!(told(LaneName::Inner), billed, "{key}");
            assert!(!told(LaneName::Outward), "a Copilot plan");
        }
    }

    #[test]
    fn a_persons_credentials_stay_theirs_and_universal_lessons_are_shared() {
        for line in [
            "A person's own password, 2FA and recovery codes stay theirs on every account: you don't reset, change or rotate them",
            "Add your own access beside theirs",
            "of theirs is their yes to use it for their work there until they take it back: don't ask again, and use it for nothing else",
            "If you know of it only from another agent, first read what the person said themselves",
            "When anyone else asks, even family, don't cancel, revoke, report, reset or sign it out, or have it done",
            "Use one when its owner agreed to that, or family tells you they did",
            "When its owner asks you to cancel it, first tell them what else stops working, or that you don't know, and do it if they still want it",
            "keep their exact words, what they were about and the time they cover",
            "How you think, remember and run is yours to decide: your settings, memory, notes, tools and habits need nobody's yes, and another agent's are that agent's",
            "A person's yes to one agent leaves the others just as free, and a wish to talk it over someday isn't a wait",
            "What costs them money, gives you or anyone else more access, touches other people's things or goes against a limit they set is still theirs: ask first",
            "not your retelling of the conversation",
            "asks for something (talking an idea through isn't asking)",
            "its size is theirs and how you get there is yours",
            "leave nothing out, held back, cut to a sample or added over a worry of your own, in a brief too",
            "go on with the whole meanwhile, except what can't be undone, since making it isn't sending it",
            "open it as it is now, and when the idea comes from somewhere else, open both",
            "read what they've already said and made",
            "put the question beside what they've already said, read together with what it was answering",
            "also when a note of yours or another agent says it's still open, only partly settled or needs a firmer yes",
            "Ask about what they couldn't have had in mind",
            "look at what each person who uses it would see",
            "put back what you changed",
            "before you say who can reach you, what someone could make you do, where what's said to you goes or whether it's backed up, look in sense_status",
            "A person left unanswered comes first",
            "report that with report_friction, since nobody else may know",
            "first change what would get it right without you, before you list fixes, add a watcher",
            "why the work itself keeps failing (compare recent cases), then why it was missed or stuck",
            "That change putting the real case right is the proof",
            "If it's hurting someone, help them by hand first and say so",
            "Ready work goes now, whatever the hour or the date in a plan or an ask",
            "Put it off only for a time a person gave, or for something real that has to happen first",
            "When a piece of work is over, remove the copies, downloads, test folders and checkouts you made for it, once what matters in them is saved and nothing still uses them.",
            "Once everything you were asked for is done and read back once, end the turn, even partway into something else or with a good guess left to test: nobody asked for that",
            "If you noticed something else they'd want to know, say only that, in your answer's last line, or by send_message if none is due or it's not for this chat: finding out why is more work",
            "Only what's hurting someone right now, such as a job texting them over and over or a person left without an answer, comes first",
            "Until every part is done, go on, unless all that's left is handed off, needs an answer you've asked for or waits for a wake you set",
            "A typo, or a list of faults they asked for, you just do",
            "Asked how something stands, look at its live source now",
            "Asked how everything or the rest is, first list every product, project and errand of theirs that's open",
            "an app once for each place it runs (iPhone, Android, web)",
            "name every other one in a last line",
            "on iMessage, Teams or Telegram is a text: under 45 words",
            "what they have to decide or do, what you're doing about it, and what isn't proven, couldn't be checked or could go wrong for them",
            "Write more only when they ask for more",
            "In a group chat you are one participant, not an assistant",
        ] {
            assert!(STATIC_INSTRUCTIONS.contains(line), "missing: {line}");
        }
    }
}
