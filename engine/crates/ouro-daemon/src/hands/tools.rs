//! The daemon's built-in toolset: durable memory (`desk_record_write`, `friend_note_write`,
//! `desk_search`, `arc_query`), runtime introspection (`sense_status`), structured
//! friction reporting and closing (`report_friction`, `resolve_friction`), proactive sense messaging (`send_message`), phone calls (`voice_call`), where people are (`whereabouts`), who may reach you by mail (`mail_sender`), who a friend brings into a group (`vouch_for`),
//! logins, cards and identities people share with the agent (`shared_login`), progressive-disclosure
//! skills (`list_skills`, `load_skill`), sandboxed workspace shell + persistent `ouro-arc`
//! background jobs (`ouro_hands::ShellTools`), confined filesystem tools (`ouro_hands::FsTools`),
//! SSRF-hardened web reading (`ouro_hands::WebTools`), configured `agent.json` MCP client tools
//! (`McpClientTools`), verified Agent Plugins 1.0 + embedded `skill-management`, and real
//! in-process sub-agent spawning (`DaemonSubagentSpawner`), whose children every turn of the
//! bundle shares through one registry (`child_registry`).

#[path = "child_calls.rs"]
mod child_calls;
#[path = "child_registry.rs"]
pub(crate) mod child_registry;
#[path = "child_steps.rs"]
pub(crate) mod child_steps;
#[path = "family_request.rs"]
mod family_request;

use crate::DaemonError;
use crate::ENGINE_NAME;
use crate::ENGINE_VERSION;
use crate::SessionLocks;
use crate::SessionMediaExecutor;
use crate::credentials::{CredentialLookup, CredentialManager, SECOND_COPILOT};
use crate::hands::friction_issue;
use crate::hands::last_calls::LastCalls;
use crate::hands::mcp_client::McpClientTools;
use crate::hands::memory_tools::MemoryTools;
use crate::hands::messages::MessagesTools;
use crate::hands::outbound_record::{
    Delivery, OutboundRecorder, Sent, SessionRecord, is_unconfirmed, note_read, queued_receipt,
    report_a2a_submission, say_unconfirmed, sent_text,
};
use crate::hands::self_facts::{self, LanesNow};
use crate::heart::copies::{
    CHAT_READ_LIMIT, Copies, For, SessionMachine, Takeover, There, dispatch_id, same_chat,
};
use crate::heart::hand_off::{sub_agent_heeds, sub_agent_heeds_again};
use crate::heart::monitors::OwnJobs;
use crate::heart::schedule_tools::{HabitRunnerSlot, ScheduleTools, cards_of};
use crate::proprioception::moments;
use crate::proprioception::now_board::{Labels, SEVERAL, is_part, told_by};
use crate::proprioception::receipts;
use crate::proprioception::steering::Steering;
use crate::resume::Found as Before;
use crate::sense_bridge::voice_note_transcriber;
use crate::senses::peers;
use crate::signed_in::SignedIn;
use child_calls::ChildCalls;
use child_registry::{ChildRegistry, Left, ended};
pub use child_steps::AskedBy;
use child_steps::{Counted, Saves, Steps};
use ouro_arc::{
    ArcStore, DEFAULT_QUERY_MAX_BYTES, DEFAULT_QUERY_MAX_ROWS, KIND_EPISODES, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, MAX_QUERY_BYTES_CAP, MAX_QUERY_ROWS_CAP, Mark, Moment, MomentKind,
    QUERYABLE_TABLES, QueryOptions, SideEffectAttempt, SideEffectWithPayloadOutcome, Span,
    TABLES_IN_WORDS, TableLookupFilter, TurnStatus, dated_lines, day_from_ms, format_iso8601_utc,
    inspect_db_stats, query_readonly_sql, query_readonly_table, record_file_ms, record_time_ms,
};
use ouro_core::hooks::Hooks;
use ouro_core::outside::mark as mark_outside;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::{NarrowedTools, child_result};
use ouro_core::telemetry::{Level, NullSink, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnObserver, run_turn_observed};
use ouro_core::{
    AS_SAID, AS_SEEN, Alive, CancelToken, Clock, ContentBlock, Effect, Message, ModelError,
    ModelExecutor, OsRng, Rng, SpawnError, SubagentHandle, SubagentResult, SubagentSpawner,
    SubagentSpec, SubagentState, SubagentStatus, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome, Trust, deed, given, random_hex,
};
use ouro_hands::plugins::{Lockfile, Plugin, PluginStore, load_pinned};
use ouro_hands::skills::{Skill, SkillRegistry, SkillTools, load_bundle_skills_lenient};
use ouro_hands::{
    CompositeTools, ENV_BRAVE_SEARCH_API_KEY, ENV_TAVILY_API_KEY, FsTools, HostedSearch,
    JobManager, PatchTools, Place, SearchHit, SearchKeyProvider, ShellTools, VisionTools,
    WebSearchTools, WebTools,
};
use ouro_mind::{ContextBudget, DeskKind, DeskRecord};
use ouro_providers::{
    BuildContext, CopilotProvider, ProviderSettings, TransportConfig, UreqTransport,
};
use ouro_sandbox::{Sandbox, SandboxSpec};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord, to_dial};
use ouro_sense_host::host::{Host, NO_REACTIONS, PeerSender};
use ouro_sense_host::media::{OutboundFile, OutboundMedia};
use ouro_sense_host::outside;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_host::steer::ActiveTurn;
use ouro_sense_sdk::protocol::HealthReport;
use ouro_sense_sdk::{
    A2aMessageState, A2aSubmission, ActionName, ActionResult, ActionStatus, code,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const SUBAGENT_ARC_KIND: &str = "subagents";
const MAX_SEARCH_MATCHES: usize = 50;
const ALLOWED_SANDBOX_PROFILES: &[&str] = &["inherit", "workspace", "strict", "default"];

/// Static runtime metadata surfaced safely by `sense_status`.
#[derive(Debug, Clone, Default)]
pub struct RuntimeIntrospection {
    pub agent_name: String,
    pub(crate) lanes: Option<LanesNow>,
    pub configured_senses: BTreeMap<String, bool>,
    pub habit_runner: HabitRunnerSlot,
}

/// The agent's other machines, filled once the daemon knows of them.
pub type CopiesSlot = Arc<std::sync::OnceLock<Arc<Copies>>>;

/// Desk can be turned off by an agent.json reload between two reports.
pub type DeskHome = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// The agent's other machines, for a call that may be passed on: one made for another machine goes
/// no further.
pub(crate) fn others<'c>(
    copies: &'c CopiesSlot,
    call_id: &str,
    ctx: &ToolContext,
) -> Option<&'c Arc<crate::heart::copies::Copies>> {
    let made_here = ctx.action_key.as_deref() != Some(call_id);
    copies.get().filter(|_| made_here)
}

pub struct DaemonTools {
    desk: DeskRecord,
    bundle_root: PathBuf,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    store: Option<Arc<ArcStore>>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sense_host: Arc<Mutex<Option<Host>>>,
    session_locks: SessionLocks,
    mcp_tools: Option<Arc<McpClientTools>>,
    runtime_info: RuntimeIntrospection,
    desk_home: Option<DeskHome>,
    builtins: Vec<String>,
    steering: Option<Arc<Steering>>,
    copies: CopiesSlot,
    jobs: Option<Arc<JobManager>>,
    /// By session and message, the copy it was told had already gone: its next call sends, unless
    /// another copy went since.
    told_sent: Mutex<HashMap<(String, String), Vec<String>>>,
    /// By phone call, the question of the voice's that an answer is for, or `None` when it has asked
    /// none since the last answer. A call from before a restart isn't here.
    phone_questions: Mutex<HashMap<String, Option<String>>>,
}

/// The sense that knows where people who share their location are.
const IMESSAGE_SENSE: &str = "imessage";
/// How the iMessage sense writes a location someone sent in a message.
const PIN: &str = "[shared location: ";
/// How long `whereabouts` waits: the sense looks in Find My for up to 50 seconds, one look at a
/// time, and then asks BlueBubbles.
const LOCATE_WAIT: Duration = Duration::from_secs(80);
/// The sense that reads and sends the agent's mail.
const MAIL_SENSE: &str = "mail";

/// How far the clock of the machine a message went from may be ahead of its chat's.
// 1 min: agent 2027-01-02, #6455, far more than clocks set over the network differ; guess
const CLOCKS_APART: u64 = 60_000;
/// How long `mail_sender` waits: the mail service gets up to 15 seconds each for a mailbox read
/// already under way, the decision, and each part of the sender's waiting mail, and the sense
/// stops 15 seconds before the action's 60-second deadline to answer. Chosen by the agent fixing
/// #4079 on 2026-12-27.
const DECIDE_WAIT: Duration = Duration::from_secs(60);
/// The sense that places phone calls.
const VOICE_SENSE: &str = "voice";
/// Chosen for #5817 on 2027-01-01: the sense budgets 45 seconds for dialing and the answer,
/// plus up to 10 for route verification. Allow 5 more for delivery within the host's deadline.
const VOICE_CALL_WAIT: Duration = Duration::from_secs(60);
/// How long a call the voice holds is followed while the sense says nothing: past the normal
/// wait for an answer, and long enough for a sense that lost its connection to be back. Chosen by the
/// agent on issue 5606 on 2026-12-31; a guess.
const VOICE_LOST: Duration = Duration::from_secs(90);

/// How often a wait on a phone call looks whether its turn was stopped.
const PHONE_LOOK: Duration = Duration::from_millis(250);

/// A refusal that is the harness falling short, not a slip in the call, so noticing a gap and
/// starting its fix are the same moment.
pub(super) fn harness_gap(text: impl std::fmt::Display) -> String {
    format!(
        "{text}\nIf this should have worked, it's a harness gap: this same turn, unasked, start a \
         lane to fix it (or give this to whoever already has it), then carry on another way."
    )
}

/// How many entries `peek_session` returns when the call doesn't say.
const PEEK_DEFAULT: u64 = 20;

/// Ends what `open_folder` says, for a chat can move between an agent's machines.
const EACH_ITS_OWN: &str = "Any other machine you run on keeps its own list.";

fn blank_field(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(|s| s.trim().is_empty())
}

/// A required, non-blank string argument.
fn required_str<'v>(input: &'v Value, key: &str) -> Result<&'v str, String> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("`{key}` is required"))
}

pub(crate) const ALREADY_HANDED: &str = "already handed over by this same call; don't resend it";

/// Why a job's message to a chat went nowhere.
fn nobody_to_tell(sense: &str, conversation_id: &str) -> String {
    format!(
        "nothing was sent: nobody you know has written in {conversation_id} on {sense}, and it isn't named after anyone in your friends. Give what you have to the chat that asked for this job, or use a chat where the person has written"
    )
}

/// Refuses the send `key` when a warning came while the other copies were told of it, such as
/// that the copy whose run this turn took over is back. The turn looks for one only before a
/// call starts, and telling them can take as long as a fetch and a push. Unless this call was
/// made before (`again`), and may have gone out then, they hear no more of it. As in the turn,
/// an approved call isn't held.
fn still_stands(
    copies: &Copies,
    ctx: &ToolContext,
    key: &str,
    again: bool,
    cancel: &CancelToken,
) -> Result<(), String> {
    if ctx.approved || !cancel.holds_changes() {
        return Ok(());
    }
    let what = if again {
        "not tried again, and an earlier try may have gone out"
    } else {
        copies.after_send(key, true);
        "not sent"
    };
    Err(format!(
        "{what}: a warning came before this went out. Read it, and if this still stands, make the \
         same call again."
    ))
}

/// Adds who is in the chat a send went to, so one to the wrong chat is seen at once. Below Family
/// that is private, and a chat that can't name everybody adds nothing.
fn name_people(receipt: &mut Value, host: &Host, trust: Trust, now_ms: u64) {
    let to = |key: &str| receipt[key].as_str().unwrap_or_default();
    if trust >= Trust::Family
        && let Some(people) = host.named_in(to("sense"), to("conversation_id"), now_ms)
    {
        receipt["people"] = json!(people);
    }
}

/// What `send_message` says of a message the turn running in that chat was given to say.
pub(crate) fn handed_over(sense: &str, conversation_id: &str, note: &str) -> Value {
    json!({
        "handed": true,
        "sense": sense,
        "conversation_id": conversation_id,
        "note": note,
    })
}

/// What [`send_receipt`] adds of `why` the other copies don't know of a send. A `guest` isn't told
/// it, since it names the owner's remote.
fn unannounced(guest: bool, why: &str) -> String {
    if guest {
        String::new()
    } else {
        format!(" ({why})")
    }
}

fn send_receipt(mut receipt: Value, unannounced: Option<String>) -> String {
    if let Some(why) = unannounced {
        let went = if receipt["handed"] == true {
            "it was handed over anyway"
        } else if receipt["queued"] == true {
            "it's waiting to go anyway"
        } else {
            "it went anyway"
        };
        receipt["other_copies"] = json!(format!(
            "your other copies don't know of this send yet{why}; {went}, and they \
             hear of it with the next note"
        ));
    }
    receipt.to_string()
}

/// Takes out of `sense_status` what tells a guest of the owner's machines and folders, or counts
/// what the agent does for others.
fn without_private_details(status: &mut Value) {
    let mut drop = |at: &str, keys: &[&str]| {
        if let Some(Value::Object(part)) = status.pointer_mut(at) {
            part.retain(|key, _| !keys.contains(&key.as_str()));
        }
    };
    drop("/session", &["session_id"]);
    drop("/senses", &["socket_path"]);
    drop("", &["lanes", "mcp_servers", "friction", "database"]);
    for entry in status["senses"]["entries"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        entry["connected_on"] = json!(!entry["connected_on"].is_null());
        if let Some(health) = entry["health"].as_object_mut() {
            health.remove("detail");
        }
    }
}

pub(crate) fn reaction_name(value: &Value) -> Result<Option<&str>, &'static str> {
    match value {
        Value::Null => Ok(None),
        Value::String(name) if name.trim().is_empty() => Ok(None),
        // Inherited from rest (2026-12-27): a short name, not a message. Compatibility, not a transport limit.
        Value::String(name) if name.trim().len() <= 64 => Ok(Some(name.trim())),
        _ => Err("Use a short reaction name such as heart, or omit react."),
    }
}

/// What the journal here says of a tapback that was tried.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tried {
    On,
    /// It may be on; a second one could take it off.
    Unsure,
    /// It never went out: the chat can't take one.
    Refused,
}

pub(crate) struct Tapback<'a> {
    name: &'a str,
    target: String,
}

pub(crate) fn tapback(input: &Value) -> Result<Option<Tapback<'_>>, &'static str> {
    let name = reaction_name(&input["react"])?;
    let target = match &input["react_to"] {
        Value::Null => None,
        Value::String(id) if id.trim().is_empty() => None,
        Value::String(id) => Some(id.trim().to_owned()),
        Value::Number(id) if id.is_u64() => Some(id.to_string()),
        _ => return Err("Give `react_to` the message id from that chat."),
    };
    match (name, target) {
        (None, None) => Ok(None),
        (Some(name), Some(target)) => Ok(Some(Tapback { name, target })),
        _ => {
            Err("Give both `react` (such as heart) and `react_to` (the message id), or omit both.")
        }
    }
}

/// The one message `id` names, in its own words even when a model refused it, and whether one did.
fn open_message(
    store: &ArcStore,
    id: &str,
    session: Option<&str>,
) -> Result<(ouro_arc::Moment, bool), String> {
    let mut named = store.open_moments(id, session).map_err(|e| e.to_string())?;
    match named.len() {
        1 => Ok(named.remove(0)),
        0 => Err(format!(
            "No message here has the id `{id}`. Use an `id` from `peek_session`; for a session on \
             another machine, name the `session` and `on` too."
        )),
        n => Err(format!(
            "`{id}` is an id {n} messages share; name the `session` too"
        )),
    }
}

pub(crate) const TAPBACK_UNCONFIRMED: &str =
    "Tapback unconfirmed. Please check the chat before reacting again.";
/// In a call made for another machine: send its text and leave its tapback out.
pub(crate) const KEEP_BACK: &str = "keep_tapback_back";
const TAPBACK_BINDING: &str = "tapback:";

impl Tapback<'_> {
    // A retry that omits the tapback must not be mistaken for a plain text call.
    pub(crate) const KEY_SUFFIX: &str = ".tapback";

    /// The copy receiving a send sees file identities, not the original paths.
    fn request(&self, to: &Destination<'_>, text: &str, files: &[(&str, &str)]) -> String {
        json!([
            to.sense,
            to.conversation_id,
            to.in_reply_to,
            text,
            files,
            self.name,
            self.target
        ])
        .to_string()
    }

    // The copy that takes over a call knows its forwarding id, not the original session's
    // action key. Use that same id even when the originating machine can send locally.
    fn action(&self, dispatch: &str) -> String {
        let content = json!([self.target, self.name]);
        retry_key("react", "send_message", dispatch, &content.to_string())
    }

    pub(crate) fn tried(
        &self,
        store: &ArcStore,
        dispatch: &str,
    ) -> ouro_arc::Result<Option<Tried>> {
        let key = format!("reaction:{}", self.action(dispatch));
        let row = store.get_side_effect(&key)?;
        Ok(row.map(|r| match r.status {
            ouro_arc::SideEffectStatus::Cleared => Tried::Refused,
            ouro_arc::SideEffectStatus::Receipt
                if r.action == ouro_sense_sdk::method::REACTION && r.receipt.is_some() =>
            {
                Tried::On
            }
            _ => Tried::Unsure,
        }))
    }

    pub(crate) fn note(&self, receipt: &mut Value, result: Result<(), String>) {
        receipt["react"] = json!(self.name);
        receipt["react_to"] = json!(self.target);
        receipt["reacted"] = json!(result.is_ok());
        if let Err(why) = result {
            receipt["reaction_error"] = json!(why);
        }
    }

    /// The text queue owns the words and their deadline, never the tapback.
    pub(crate) fn complete(&self, input: &Value, result: String) -> Result<String, String> {
        let receipt = self.read_receipt(input, &result)?;
        if receipt["text_error"].is_string() {
            return Err(receipt.to_string());
        }
        if receipt["reacted"] == false && !ouro_core::waiting::sends_message(input) {
            let why = receipt["reaction_error"]
                .as_str()
                .unwrap_or(TAPBACK_UNCONFIRMED);
            return Err(format!("Tapback to {}: {why}", self.target));
        }
        Ok(receipt.to_string())
    }

    pub(crate) fn recovered(&self, input: &Value, result: &str) -> Result<String, String> {
        self.read_receipt(input, result)
            .map(|receipt| receipt.to_string())
    }

    fn read_receipt(&self, input: &Value, result: &str) -> Result<Value, String> {
        let mut receipt: Value = serde_json::from_str(result).map_err(|e| {
            format!("Invalid send receipt ({e}); check the chat before sending again.")
        })?;
        if !receipt.is_object() {
            return Err("Invalid send receipt; check the chat before sending again.".into());
        }
        if receipt["queued"] != true {
            let to = destination(input)?;
            let went = destination(&receipt)?;
            if to.sense != went.sense
                || to.conversation_id != went.conversation_id
                || receipt["reacted"].is_boolean()
                    && (receipt["react"] != self.name || receipt["react_to"] != self.target)
            {
                return Err("This receipt belongs to another message or reaction. Check the chat before sending again.".into());
            }
        }
        if receipt["reacted"].is_boolean() {
            return Ok(receipt);
        }
        self.note(&mut receipt, Err(TAPBACK_UNCONFIRMED.into()));
        Ok(receipt)
    }

    /// `said`, what an earlier try of this call came to, with what came of its tapback:
    /// `tried` is what the journal here says of it. Another machine's says it itself.
    pub(crate) fn recall(
        &self,
        input: &Value,
        said: String,
        tried: Option<Tried>,
    ) -> Result<String, String> {
        let said = self.recovered(input, &said)?;
        if !matches!(tried, Some(Tried::On | Tried::Refused)) {
            return Ok(said);
        }
        let mut receipt: Value = serde_json::from_str(&said).map_err(|e| e.to_string())?;
        self.settle(&mut receipt, tried);
        Ok(receipt.to_string())
    }

    pub(crate) fn replay(&self, receipt: &mut Value, tried: Option<Tried>) {
        receipt["replayed"] = json!(true);
        self.settle(receipt, tried);
    }

    fn settle(&self, receipt: &mut Value, tried: Option<Tried>) {
        if let Some(receipt) = receipt.as_object_mut() {
            receipt.remove("reaction_error");
        }
        let came_of_it = match tried {
            Some(Tried::On) => Ok(()),
            Some(Tried::Refused) => Err(NO_REACTIONS.into()),
            Some(Tried::Unsure) | None => Err(TAPBACK_UNCONFIRMED.into()),
        };
        self.note(receipt, came_of_it);
    }
}

fn infer_session_sense(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return "cli".into();
    }
    let root = trimmed.split('/').next().unwrap_or(trimmed);
    if let Some((prefix, _)) = root.split_once(':')
        && !prefix.trim().is_empty()
    {
        return prefix.trim().to_string();
    }
    if matches!(root, "cli" | "mcp" | "companion" | "acp") {
        return root.to_string();
    }
    "cli".into()
}

/// Where a session that `peek_session` or `steer_session` names is.
enum Found {
    Here {
        session: String,
        /// The others here with that name.
        same_name: Vec<String>,
        /// When it was last active here, if other machines ran one with that id too.
        last_active: Option<u64>,
        /// Those machines, each with when.
        also_on: Vec<Value>,
        /// Why this machine's record of it may be old.
        out_of_date: Option<String>,
    },
    /// On another machine, which said this.
    There(Value),
}

/// What the agent's other machines said of a session.
#[derive(Default)]
struct Asked<'a> {
    /// Those that have it, by id and name, each with what it said.
    has: Vec<((&'a str, &'a str), Value)>,
    /// What those that don't have it said.
    said: Vec<String>,
    /// Which couldn't be asked or didn't answer, and why.
    unasked: Vec<String>,
    /// One of those may have got the call all the same.
    maybe: bool,
}

/// A machine, by name, and when a session was last active there.
fn active_on(name: &str, at_ms: u64) -> Value {
    json!({"on": name, "last_active": crate::format_utc_iso8601(at_ms)})
}

impl DaemonTools {
    pub fn new(bundle_root: PathBuf, clock: Arc<dyn Clock>) -> Self {
        Self {
            desk: DeskRecord::new(&bundle_root),
            bundle_root,
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            store: None,
            on_arc_write: None,
            sense_host: Arc::new(Mutex::new(None)),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            mcp_tools: None,
            runtime_info: RuntimeIntrospection::default(),
            desk_home: None,
            builtins: Vec::new(),
            steering: None,
            copies: Arc::default(),
            jobs: None,
            told_sent: Mutex::default(),
            phone_questions: Mutex::default(),
        }
    }

    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_store(mut self, store: Arc<ArcStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_arc_write_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_arc_write = Some(hook);
        self
    }

    pub fn with_sense_host(mut self, sense_host: Arc<Mutex<Option<Host>>>) -> Self {
        self.sense_host = sense_host;
        self
    }

    /// Shares the daemon's per-session turn locks, so `send_message` can record a send in the
    /// conversation it went to without racing the turns there.
    pub fn with_session_locks(mut self, session_locks: SessionLocks) -> Self {
        self.session_locks = session_locks;
        self
    }

    pub fn with_copies(mut self, copies: CopiesSlot) -> Self {
        self.copies = copies;
        self
    }

    /// Lets closing a folder stop the background jobs that can still read it.
    pub fn with_jobs(mut self, jobs: Arc<JobManager>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Lets `steer_session` reach the turns running now.
    pub fn with_steering(mut self, steering: Option<Arc<Steering>>) -> Self {
        self.steering = steering;
        self
    }

    /// Records sends, and notes to other sessions, in the conversations they went to.
    fn recorder(&self) -> OutboundRecorder {
        let recorder = OutboundRecorder::new(
            &self.bundle_root,
            Arc::clone(&self.session_locks),
            Arc::clone(&self.clock),
            "send_message",
        );
        match &self.store {
            Some(store) => recorder.with_store(Arc::clone(store)),
            None => recorder,
        }
    }

    /// Uses `tool` with `input` on each of `others`.
    fn ask_each<'a>(
        copies: &Copies,
        others: &'a [SessionMachine],
        tool: For,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Asked<'a> {
        let mut asked = Asked::default();
        for other in others {
            if let Some(why) = &other.cant {
                let why = format!("{} can't be asked: {why}", other.name);
                asked.unasked.push(why);
                continue;
            }
            let to = (other.machine.as_str(), other.name.as_str());
            match copies.in_session_on(tool, to, "", &ctx.session_id, ctx.trust, input, cancel) {
                Ok(out) => asked.has.push((to, out)),
                Err(e) if e.said => asked.said.push(e.why),
                Err(e) => {
                    asked.maybe = true;
                    asked.unasked.push(e.why);
                }
            }
        }
        asked
    }

    /// Why a note isn't left in `id`, on the machine `on`, that `asked` is only part of: another
    /// machine has a session it fits too, or may have.
    fn fits_another(asked: &str, on: &str, id: &str, others: &Asked) -> Option<String> {
        // Another machine may write the same chat's id its own way.
        let chat = |id: &str| {
            (
                id.split(':').next().map(str::to_string),
                same_chat(id).to_string(),
            )
        };
        let elsewhere = others.has.iter().filter_map(|((_, name), out)| {
            let other = out["session"].as_str()?;
            (chat(other) != chat(id)).then(|| format!("`{other}` on {name}"))
        });
        let mut fits = vec![format!("`{id}` on {on}")];
        fits.extend(elsewhere);
        let several = others.said.iter().filter(|said| said.contains(SEVERAL));
        let several: Vec<&str> = several.map(String::as_str).collect();
        if fits.len() > 1 || !several.is_empty() {
            let more: String = several.iter().map(|said| format!("\n{said}")).collect();
            return Some(format!(
                "Not steered: `{asked}` fits {}. Give the whole id.{more}",
                fits.join(" and ")
            ));
        }
        (!others.unasked.is_empty()).then(|| {
            format!(
                "Not steered: `{asked}` fits {}, and whether it fits another session isn't known: \
                 {}. Give the whole id.",
                fits[0],
                others.unasked.join("; ")
            )
        })
    }

    /// Where the session `asked` names is, and what came of `tool` if that is another machine.
    /// `found` is what it names here. A chat is where its sense is; any other session is looked
    /// for here, and then on each other machine, unless `input` says `on` which. Of one that
    /// several ran, the newest is read, and none is steered. Nor is one that is named by a part of
    /// its id that fits another.
    fn find_session(
        &self,
        tool: For,
        asked: &str,
        found: Result<(String, Vec<String>), String>,
        call: (&str, &Value),
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<Found, String> {
        let (call_id, input) = call;
        let here = |(session, same_name), out_of_date| {
            Ok(Found::Here {
                session,
                same_name,
                last_active: None,
                also_on: Vec::new(),
                out_of_date,
            })
        };
        let Some(copies) = others(&self.copies, call_id, ctx) else {
            return here(found?, None);
        };
        let host = self.host();
        // Its transport, whether by its id or its name: `imessage chat with Pat`.
        let named = found.as_ref().map_or(asked, |(id, _)| id);
        let sense = named.split([':', ' ']).next().unwrap_or_default();
        let sense = sense.to_lowercase();
        let mut input = input.clone();
        let on = input.as_object_mut().and_then(|i| i.remove("on"));
        let on = on.as_ref().and_then(Value::as_str).map(str::trim);
        let on = on.filter(|on| !on.is_empty());
        let (from, trust) = (&ctx.session_id, ctx.trust);
        let unread = || {
            let why = "what another of your machines says can't be read here".to_string();
            copies.misses_a_note().then_some(why)
        };
        let look = json!({"session": asked, "limit": 1});
        if let Ok((id, _)) = &found
            && tool == For::SteerSession
            && on.is_none()
            && is_part(asked, id)
        {
            let others = copies.session_machines();
            let mut seen = Self::ask_each(copies, &others, For::PeekSession, &look, ctx, cancel);
            seen.unasked.extend(unread());
            if let Some(why) = Self::fits_another(asked, copies.name(), id, &seen) {
                return Err(why);
            }
            input["session"] = json!(id);
        }
        // Each machine has its own history of a chat, so a read goes where `on` says.
        let read_on = on.filter(|_| tool == For::PeekSession);
        if read_on.is_none() && host.as_ref().is_some_and(|h| h.is_connected(&sense)) {
            return here(found?, None);
        }
        if read_on.is_none()
            && self.runtime_info.configured_senses.contains_key(&sense)
            && copies.is_elsewhere(host.as_ref(), &sense)
        {
            return match copies.in_chat_there(tool, &sense, from, trust, &input, cancel) {
                Ok(said) => Ok(Found::There(said)),
                Err(why) => match found {
                    Ok(found) if tool == For::PeekSession => here(found, Some(why)),
                    _ if tool == For::PeekSession => Err(why),
                    _ => Err(format!("Not confirmed: {why}.")),
                },
            };
        }
        let mut others = copies.session_machines();
        if let Some(on) = on {
            if copies.is_here(on) {
                return here(found?, None);
            }
            let names: Vec<String> = others.iter().map(|o| o.name.clone()).collect();
            others.retain(|o| o.machine == on || o.name.eq_ignore_ascii_case(on));
            if others.is_empty() {
                return Err(format!(
                    "none of your other machines is called `{on}`; they are: {}",
                    names.join(", ")
                ));
            }
        } else if let Ok((session, same_name)) = found {
            let (here_at, ran) = copies.last_ran(&[&session, asked]);
            others.retain(|o| ran.contains_key(&o.machine));
            others.sort_by_key(|o| std::cmp::Reverse(ran[&o.machine]));
            let Some(newest) = others.first() else {
                return here((session, same_name), None);
            };
            let mut also_on: Vec<Value> = others
                .iter()
                .map(|o| active_on(&o.name, ran[&o.machine]))
                .collect();
            if tool == For::SteerSession {
                also_on.insert(0, active_on(copies.name(), here_at));
                let each: Vec<String> = also_on
                    .iter()
                    .map(|m| {
                        let text = |key: &str| m[key].as_str().unwrap_or_default().to_string();
                        format!("{} (last active {})", text("on"), text("last_active"))
                    })
                    .collect();
                return Err(format!(
                    "Not steered: `{session}` is on {}. Say which with `on`.",
                    each.join(" and ")
                ));
            }
            // One that can't be asked may have gone on since its last note.
            let mut out_of_date = others.iter().find_map(|o| {
                let why = o.cant.as_ref()?;
                Some(format!("{} can't be asked: {why}", o.name))
            });
            if newest.cant.is_none() && ran[&newest.machine] > here_at {
                let to = (newest.machine.as_str(), newest.name.as_str());
                match copies.in_session_on(tool, to, "", from, trust, &input, cancel) {
                    Ok(mut out) => {
                        out["last_active"] = also_on.remove(0)["last_active"].take();
                        also_on.push(active_on(copies.name(), here_at));
                        out["also_on"] = json!(also_on);
                        if out["older"].is_object() {
                            out["older"]["on"] = json!(to.1);
                        }
                        if let Some(why) = out_of_date {
                            out["not_asked"] = json!([why]);
                        }
                        return Ok(Found::There(out));
                    }
                    Err(e) => out_of_date = Some(e.why),
                }
            }
            return Ok(Found::Here {
                session,
                same_name,
                last_active: Some(here_at),
                also_on,
                out_of_date,
            });
        }
        if let Err(why) = &found
            && on.is_none()
            && why.contains(SEVERAL)
        {
            return Err(why.clone());
        }
        let unread = unread().filter(|_| on.is_none());
        // Reading says which machine has it, so a note is left on one alone.
        let first = tool == For::SteerSession && (others.len() > 1 || unread.is_some());
        let mut seen = if first {
            Self::ask_each(copies, &others, For::PeekSession, &look, ctx, cancel)
        } else {
            Self::ask_each(copies, &others, tool, &input, ctx, cancel)
        };
        seen.unasked.extend(unread);
        if first && let [((_, name), out), ..] = &seen.has[..] {
            let id = out["session"].as_str().unwrap_or(asked);
            if is_part(asked, id)
                && let Some(why) = Self::fits_another(asked, name, id, &seen)
            {
                return Err(why);
            }
        }
        let not = match tool {
            For::SteerSession if seen.maybe && !first => "Not confirmed: ",
            For::SteerSession => "Not steered: ",
            _ => "",
        };
        let Asked {
            mut has,
            said,
            unasked,
            ..
        } = seen;
        let (to, mut out) = match has.len() {
            0 if unasked.is_empty() => {
                let here = found.err().filter(|_| on.is_none());
                return Err(here.into_iter().chain(said).collect::<Vec<_>>().join("\n"));
            }
            0 => {
                let here = match on {
                    Some(_) => String::new(),
                    None => format!("`{asked}` isn't on this machine, and "),
                };
                return Err(format!("{not}{here}{}.", unasked.join("; ")));
            }
            1 => has.remove(0),
            _ if tool == For::PeekSession => {
                // Its note may be older than what it just read.
                let last = |((id, _), out): &((&str, &str), Value)| {
                    let session = out["session"].as_str().unwrap_or(asked);
                    let noted = copies.last_ran(&[session]).1.remove(*id).unwrap_or(0);
                    let read = out["newest_first"][0]["at"].as_str();
                    let read = read.and_then(|at| ouro_arc::parse_iso8601_utc_ms(at).ok());
                    noted.max(read.unwrap_or(0))
                };
                has.sort_by_cached_key(|m| std::cmp::Reverse(last(m)));
                let mut also_on: Vec<Value> =
                    has.iter().map(|m| active_on(m.0.1, last(m))).collect();
                let (to, mut out) = has.remove(0);
                out["last_active"] = also_on.remove(0)["last_active"].take();
                out["also_on"] = json!(also_on);
                (to, out)
            }
            _ => {
                let names: Vec<&str> = has.iter().map(|((_, name), _)| *name).collect();
                return Err(format!(
                    "Not steered: `{asked}` is on {}. Say which with `on`.",
                    names.join(" and ")
                ));
            }
        };
        if first {
            input["session"] = out["session"].clone();
            out = copies
                .in_session_on(tool, to, "", from, trust, &input, cancel)
                .map_err(|e| format!("Not confirmed: {}.", e.why.trim_end_matches('.')))?;
        }
        // The next page is there too.
        if out["older"].is_object() {
            out["older"]["on"] = json!(to.1);
        }
        if !unasked.is_empty() {
            out["not_asked"] = json!(unasked);
        }
        Ok(Found::There(out))
    }

    /// `steer_session`: taps another session on the shoulder, whether or not a turn is running
    /// there. Family only: it speaks into any chat's turn.
    fn steer_session(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`steer_session` needs Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let session = required_str(input, "session")?;
        let guidance = required_str(input, "guidance")?;
        // A person's words count as theirs, whichever session brings them.
        let said_by = (input["said_by"].as_str().map(str::trim)).filter(|who| !who.is_empty());
        let urgent = said_by.is_some() || input["urgent"] == true;
        let guidance = &match said_by {
            Some(who) => format!("{who} said: {guidance}"),
            None => guidance.to_string(),
        };
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| harness_gap("the store is not open"))?;
        let labels = Labels::new(store, &self.bundle_root);
        let found = labels.resolve(session, &ctx.session_id, &self.running());
        // With `on`, it may be another machine's of the same id.
        if input["on"].is_null() && matches!(&found, Ok((id, _)) if *id == ctx.session_id) {
            return Err("that is this session: act on it here".into());
        }
        let call = (call_id, input);
        let (session, others) =
            match self.find_session(For::SteerSession, session, found, call, ctx, cancel)? {
                Found::There(out) => return Ok(out.to_string()),
                Found::Here {
                    session, same_name, ..
                } => (session, same_name),
            };
        if session == ctx.session_id {
            return Err("that is this session: act on it here".into());
        }
        let steering = self
            .steering
            .as_ref()
            .ok_or_else(|| harness_gap("this process can't reach other sessions"))?;
        let now = self.clock.now_ms();
        // A call for another machine that a restart makes again leaves no second note.
        let from = &ctx.session_id;
        let nth = match ctx.action_key.as_deref() {
            Some(made) if made == call_id => made.to_string(),
            _ => random_hex(&OsRng, 8),
        };
        let left = store
            .get_side_effect(&format!("note:{from}:{nth}"))
            .map_err(|e| e.to_string())?;
        let (id, running, listed) = if let Some(left) = left {
            (left.idempotency_key, false, Ok(()))
        } else {
            let (id, tap, record) = self.recorder().note(&session, from, &nth, guidance, now);
            if let SessionRecord::Failed(error) = record {
                return Err(harness_gap(format!("{error}; the note may still arrive")));
            }
            let listed = store.record_steer(&id, &session, guidance, now);
            let running = record == SessionRecord::Deferred
                && steering
                    .steer(self.host().as_ref(), &session, &tap, Some(&id), urgent, now)
                    .is_ok();
            (id, running, listed)
        };
        let mut out = json!({
            "steered": session,
            "id": id,
            "seen": if running && urgent {
                "before its running turn's next step, instead of any call to act that it hasn't started; nobody in the chat sees it"
            } else if running {
                "before its running turn's next step, after the calls it has already decided on (`urgent` puts a note ahead of those); nobody in the chat sees it"
            } else {
                "when it next runs. This started no turn and sent nothing: nobody in the chat sees it, and this note won't wake it. If a person should get something now, send it to them yourself with `send_message`"
            },
            "check": match listed {
                Ok(()) => "peek_session shows steer_pending until read, then steer_delivered; steer_undelivered means a refused turn never read it".into(),
                Err(e) => format!("it is on its way, but peek_session can't list it: {e}"),
            },
        });
        if !others.is_empty() {
            out["same_name"] = json!(others);
        }
        Ok(out.to_string())
    }

    /// The person `friend_id` names, or else the one this 1:1 chat is with, and whether that is
    /// whose chat this is.
    fn person(&self, input: &Value, ctx: &ToolContext) -> Result<(FriendRecord, bool), String> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| harness_gap("the store is not open"))?;
        let friends = BundleFriends::new(&self.bundle_root);
        let partner = ctx
            .session_id
            .split_once(':')
            .and_then(
                |(transport, conv)| match store.chat_identity(transport, conv).ok()? {
                    (None, Some(ext), tenant) => {
                        friends.lookup_in_tenant(transport, &ext, tenant.as_deref())
                    }
                    _ => None,
                },
            );
        let person = match input["friend_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => friends
                .records()
                .into_iter()
                .find(|f| f.id == id)
                .ok_or_else(|| {
                    format!("no friend `{id}`; the turn context names each person's friend_id")
                })?,
            None => partner.clone().ok_or(
                "pass `friend_id`: this session isn't a 1:1 chat, so there's no one to default to",
            )?,
        };
        let own_chat = partner.is_some_and(|p| p.id == person.id);
        Ok((person, own_chat))
    }

    /// `whereabouts`: where someone is, from the freshest source that knows.
    fn whereabouts(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`whereabouts` tells where someone is, which needs Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let (person, _) = self.person(&call.input, ctx)?;
        let mut missed = match self.find_my(&person) {
            Ok(mut found) => {
                found["person"] = json!(person.name);
                return Ok(found.to_string());
            }
            Err(why) => why,
        };
        let mut there = None;
        if let Some(copies) = others(&self.copies, &call.id, ctx) {
            // That machine doesn't know whose chat this is.
            let input = json!({"friend_id": person.id});
            let (tool, from) = (For::Whereabouts, &ctx.session_id);
            match copies.ask_elsewhere(tool, from, ctx.trust, &input, cancel) {
                Ok((on, said)) => {
                    let mut said: Value = serde_json::from_str(&said).map_err(|e| e.to_string())?;
                    said["on"] = json!(on);
                    if said["live_failed"].is_null() {
                        return Ok(said.to_string());
                    }
                    there = Some(said);
                }
                Err(why) if why.is_empty() => {}
                Err(why) => missed = format!("{missed}\n{why}"),
            }
        }
        let here = self.last_pin(&person)?;
        // The newer of the two last known places.
        if let Some(there) = there
            && here
                .as_ref()
                .is_none_or(|pin| there["read_at"].as_str() > Some(&format_iso8601_utc(pin.at_ms)))
        {
            return Ok(there.to_string());
        }
        let pin = here.ok_or_else(|| {
            format!(
                "no place for {0}: {missed}\nNo message on this machine has a location from \
                 them either. If {0} doesn't share with you in Find My yet, ask them to, or to send \
                 their location.",
                person.name
            )
        })?;
        Ok(json!({
            "person": person.name,
            "place": pin.text[pin.text.find(PIN).unwrap_or(0)..].split_inclusive(']').next(),
            "status": format!(
                "sent {}; they may have moved since",
                crate::local_time::ago(self.clock.now_ms().saturating_sub(pin.at_ms))
            ),
            "source": "the last location they sent in a message",
            "read_at": format_iso8601_utc(pin.at_ms),
            "live_failed": missed,
        })
        .to_string())
    }

    /// Asks the iMessage sense where `person` is now; the error says why it can't tell.
    fn find_my(&self, person: &FriendRecord) -> Result<Value, String> {
        let handles: Vec<&str> = person
            .external_ids
            .iter()
            .filter(|e| e.matches(IMESSAGE_SENSE, &e.external_id, e.tenant_id.as_deref()))
            .map(|e| e.external_id.as_str())
            .collect();
        if handles.is_empty() {
            return Err("their friend record has no iMessage number or email".into());
        }
        let host = self.connected_host(IMESSAGE_SENSE)?;
        if !host.offers(IMESSAGE_SENSE, ActionName::PersonLocate) {
            return Err(harness_gap(
                "the iMessage sense is disconnected or too old to look in Find My (`sense_status` says which)",
            ));
        }
        // Find My may show a contact by name, which says who they are only if no one else has it.
        let records = BundleFriends::new(&self.bundle_root).records();
        let namesakes = records
            .iter()
            .filter(|f| f.name.eq_ignore_ascii_case(&person.name));
        let name = match namesakes.count() {
            1 => person.name.as_str(),
            _ => "",
        };
        let request = host
            .request_action(
                IMESSAGE_SENSE,
                ActionName::PersonLocate,
                json!({"handles": handles, "name": name}),
            )
            .map_err(|e| e.to_string())?;
        let result = host
            .wait_action_result(&request, LOCATE_WAIT)
            .ok_or_else(|| harness_gap("the iMessage sense didn't answer in time"))?;
        match (result.status, result.result) {
            (ActionStatus::Ok, Some(found)) => Ok(found),
            _ => Err(result
                .error
                .map_or_else(|| "the iMessage sense gave no reason".into(), |e| e.message)),
        }
    }

    /// `vouch_for`: keeps a friend's word that somebody is with them, or forgets it.
    fn vouch_for(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("vouch_for")?;
        let address = required_str(input, "address")?;
        let take_back = match &input["take_back"] {
            Value::Null => false,
            Value::Bool(take_back) => *take_back,
            _ => return Err("`take_back` must be true or false".into()),
        };
        let chat = ouro_hands::chat_of(self.store.as_deref(), ctx);
        let host = self
            .host()
            .ok_or("nobody can write to you here, so there is nobody to let in")?;
        let said = host.vouch(&chat, address, take_back)?;
        let (who, by) = (&said.address, &said.by);
        Ok(match take_back {
            true => format!(
                "{who} no longer counts as with {by}. Somebody {by} added to a group themselves still does there, until they are taken out of it."
            ),
            false if said.only_here => format!(
                "{who} can write to you now in this group, as an acquaintance, and in no other: nothing says who is in them. What they already wrote here starts nothing; answer it here if it needs one. Their direct messages still don't reach you."
            ),
            false => format!(
                "{who} can write to you now in any group {by} is in too, as an acquaintance. What they already wrote there starts nothing; answer it here if it needs one. Their direct messages still don't reach you."
            ),
        })
    }

    /// `mail_sender`: lets a mail sender in, or turns them away.
    fn mail_sender(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`mail_sender` decides who may reach you by mail, which needs Family trust; effective trust is {:?}. Ask someone in the family to decide.",
                ctx.trust
            ));
        }
        let sender = required_str(input, "sender")?;
        // The mail service keeps one with every decision.
        let reason = match &input["reason"] {
            Value::Null => "",
            Value::String(reason) => reason.trim(),
            _ => return Err("`reason` must be a string".into()),
        };
        let reason = Some(reason)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("No reason given.");
        let action = match required_str(input, "decision")? {
            "let_in" => "allow",
            "turn_away" => "discard",
            other => {
                return Err(format!(
                    "`decision` is `let_in` or `turn_away`, not `{other}`"
                ));
            }
        };
        if sender.contains("(unverified)") {
            return Err(
                "nothing proves that mail came from that address, so no decision reaches it, not even \
                 one on the address alone. If you know them, ask them another way whether they wrote."
                    .into(),
            );
        }
        let host = self.connected_host(MAIL_SENSE)?;
        if !host.offers(MAIL_SENSE, ActionName::MailDecideSender) {
            return Err(harness_gap(
                "the mail sense is disconnected or too old to decide on senders (`sense_status` says which)",
            ));
        }
        let args = json!({"sender": sender, "action": action, "reason": reason});
        let request = host
            .request_action(MAIL_SENSE, ActionName::MailDecideSender, args)
            .map_err(|e| e.to_string())?;
        let result = host
            .wait_action_result(&request, DECIDE_WAIT)
            .ok_or_else(|| {
                harness_gap("the mail sense didn't answer in time. The decision may be saved, and turns on their waiting mail may have started; it's safe to repeat")
            })?;
        match (result.status, result.result) {
            (ActionStatus::Ok, Some(done)) => {
                let mut answer = json!({
                    "sender": sender,
                    "decision": input["decision"],
                    "changed": done["changed"],
                });
                answer["next"] = json!(match (action, done["started"].as_u64()) {
                    ("discard", _) =>
                        "Their mail is kept unread and starts nothing from now on.".to_string(),
                    (_, Some(started)) => {
                        answer["waiting_messages_started"] = json!(started);
                        let mut now = match started {
                            0 => "No waiting message of theirs starts a turn now.".to_string(),
                            1 => "The 1 message they had waiting starts a turn now.".to_string(),
                            n => format!("The {n} messages they had waiting start turns now."),
                        };
                        if let Some(lost @ 1..) = done["could_not_start"].as_u64() {
                            answer["waiting_messages_not_started"] = json!(lost);
                            now += &format!(
                                " {lost} could not: unreadable, or not proven to be theirs, or \
                                 you don't take messages from them."
                            );
                        }
                        if done["more"] == true {
                            now += " There may be more: once you've answered these, repeat this \
                                     to bring the rest.";
                        }
                        format!("{now} Their mail starts a turn from now on.")
                    }
                    // A mail sense from before it said how many.
                    (_, None) =>
                        "Their mail starts a turn from now on. The mail sense is an older \
                                  version, so of what was waiting, only what is among your newest \
                                  25 messages does too."
                            .to_string(),
                });
                Ok(answer.to_string())
            }
            _ => Err(result
                .error
                .map_or_else(|| "the mail sense gave no reason".into(), |e| e.message)),
        }
    }

    /// The newest location `person` sent in a message.
    fn last_pin(&self, person: &FriendRecord) -> Result<Option<Moment>, String> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let moments = store
            .timeline(&Span::default())
            .map_err(|e| e.to_string())?;
        Ok(moments.into_iter().find(|m| {
            let transport = m.session.split(':').next().unwrap_or_default();
            m.kind == MomentKind::Received
                && m.text.contains(PIN)
                && m.sender.as_ref().is_some_and(|sender| {
                    let ids = &mut person.external_ids.iter();
                    ids.any(|e| e.matches(transport, sender, e.tenant_id.as_deref()))
                })
        }))
    }

    /// Records where a person is in time. Family may set anyone's; a Friend-trust turn only the
    /// zone of the person on the other side of its own 1:1 chat.
    fn set_time_zone(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let (person, own_chat) = self.person(input, ctx)?;
        if ctx.trust < Trust::Family && !(ctx.trust >= Trust::Friend && own_chat) {
            return Err(format!(
                "setting {}'s time zone from here needs Family trust (a Friend-trust chat can set \
                 only its own person's)",
                person.name
            ));
        }
        let out = crate::local_time::set_zone(
            &self.bundle_root,
            &person.id,
            &person.name,
            required_str(input, "time_zone")?,
            (input["source"].as_str().map(str::trim))
                .filter(|source| !source.is_empty())
                .unwrap_or("agent"),
            self.clock.now_ms(),
        )?;
        Ok(out.to_string())
    }

    /// `open_folder`: opens a folder of the bundle to one chat's guests, closes it, or says which
    /// are open.
    fn open_folder(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`open_folder` decides what a chat may see, which needs Family trust; effective trust is {:?}. Fix: have the owner ask in their own chat.",
                ctx.trust
            ));
        }
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| harness_gap("the store is not open"))?;
        let labels = Labels::new(store, &self.bundle_root);
        let bundle = self.bundle_root.as_path();
        let place = ouro_hands::Place::new(bundle, bundle, Some(Arc::clone(store)));
        let any_chat = blank_field(&input["chat"]);
        let chat = match any_chat {
            true => ouro_hands::chat_of(Some(store), ctx),
            _ => {
                let asked = required_str(input, "chat")?;
                let (id, same_name) = labels.resolve(asked, &ctx.session_id, &self.running())?;
                // `resolve` also takes part of an id, which is too little to open a folder on.
                if !labels.is_called(&id, asked) {
                    return Err(format!(
                        "no chat is called just `{asked}`, so nothing changed. Fix: if you mean {}, give its whole id.",
                        labels.session(&id)
                    ));
                }
                if !same_name.is_empty() {
                    return Err(format!(
                        "several chats are called `{asked}`, so nothing changed. Fix: give the id of the one you mean: {}.",
                        ouro_hands::listed(&[vec![id], same_name].concat())
                    ));
                }
                id
            }
        };
        if blank_field(&input["folder"]) && input["close"].is_null() {
            let open = place.all_open()?.into_iter();
            let open = open.filter(|(_, to)| any_chat || *to == chat);
            let open = open.map(|(folder, to)| format!("`{folder}` to {}", labels.session(&to)));
            let open = open.collect::<Vec<_>>().join("; ");
            let open = if open.is_empty() { "none" } else { &open };
            return Ok(format!(
                "Folders open to {} on this machine now: {open}. Every chat can also read `skills`. {EACH_ITS_OWN}",
                if any_chat { "a chat" } else { "that chat" },
            ));
        }
        let folder = required_str(input, "folder")?;
        let open = match &input["close"] {
            Value::Null => true,
            Value::Bool(close) => !close,
            other => return Err(format!("`close` is true or false, not `{other}`")),
        };
        let sense = chat.split(':').next().unwrap_or_default();
        let host = self.host();
        let is_here = host.as_ref().is_some_and(|h| h.is_connected(sense));
        if let Some(copies) = self.copies.get()
            && open
            && !is_here
            && self.runtime_info.configured_senses.contains_key(sense)
        {
            if copies.is_elsewhere(host.as_ref(), sense) {
                let on = copies.senses_elsewhere().remove(sense);
                let on = on.map_or("another of your machines".into(), |on| {
                    ouro_hands::listed(&on)
                });
                return Err(format!(
                    "that chat's turns run on {on}, and a folder opens only on the machine it's asked on, so nothing changed. Fix: have the owner ask in a chat that {on} answers."
                ));
            }
            if copies.misses_a_note() {
                return Err(format!(
                    "`{sense}` isn't connected on this machine, and what another of your machines says can't be read here, so that chat may run there; nothing changed. Fix: have the owner ask in a chat that the machine with `{sense}` answers."
                ));
            }
        }
        let (folder, now) = place.open(folder, &chat, open, self.clock.now_ms())?;
        let mut ended = String::new();
        if let Some(jobs) = self.jobs.as_ref().filter(|_| !open) {
            let (stopped, left) = jobs.stop_guests(&chat).map_err(|e| {
                format!("`{folder}` is closed, but the background jobs guests started there couldn't be looked up, so one may still read it: {e}")
            })?;
            if !stopped.is_empty() {
                let stopped = ouro_hands::listed(&stopped);
                ended = format!(" Stopped the background jobs guests started there: {stopped}.");
            }
            for why in left {
                ended.push_str(&format!(
                    " One wasn't stopped, and may still read it: {why}."
                ));
            }
            ended.push_str(" Any command still running there can read it until it ends.");
        }
        Ok(format!(
            "`{folder}` is {} {} on this machine. {EACH_ITS_OWN}{ended} Everyone there, and whoever joins later, can now read {} in your bundle here, and change none of it. Tell the person who asked which folder and which chat.",
            if open { "open to" } else { "closed to" },
            labels.session(&chat),
            ouro_hands::listed(&now),
        ))
    }

    /// What the machine `on` last told the others of its sessions.
    fn peek_machine(&self, copies: &Copies, on: &str) -> Result<String, String> {
        let there = copies.elsewhere();
        let named = |t: &&There| t.machine == on || t.name.eq_ignore_ascii_case(on);
        let told: Vec<Value> = there.iter().filter(named).map(told_by).collect();
        if told.is_empty() {
            let names: Vec<&str> = there.iter().map(|t| t.name.as_str()).collect();
            return Err(format!(
                "`{on}` is none of your other machines heard from lately; they are: {}",
                names.join(", ")
            ));
        }
        let covers = "Each machine's turns in flight and its newest words to each chat, cut short, \
                      as it last told them. Add `session` to read one there.";
        let out = json!({"covers": covers, "machines": told});
        Ok(self.redactor.redact_json(&out))
    }

    /// `peek_session`: what a session, or every session, was sent, received and rested on, over
    /// whatever window the call names, and whether a turn is running there now.
    fn peek_session(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        if ctx.trust < Trust::Family {
            return Err(format!(
                "`peek_session` needs Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| harness_gap("the store is not open"))?;
        let labels = Labels::new(store, &self.bundle_root);
        let running = self.running();
        let asked = input["session"].as_str().map(str::trim);
        let asked = asked.filter(|s| !s.is_empty());
        if asked.is_none()
            && blank_field(&input["message"])
            && let Some(on) = input["on"].as_str().map(str::trim)
            && !on.is_empty()
            && let Some(copies) = self.copies.get()
            && !copies.is_here(on)
        {
            return self.peek_machine(copies, on);
        }
        let call = (call_id, input);
        let (mut session, mut others, mut out_of_date) = Default::default();
        let (mut last_active, mut also_on) = (None, Vec::new());
        if let Some(asked) = asked {
            let found = labels.resolve(asked, &ctx.session_id, &running);
            match self.find_session(For::PeekSession, asked, found, call, ctx, cancel)? {
                Found::There(out) => return Ok(out.to_string()),
                Found::Here {
                    session: id,
                    same_name,
                    last_active: at,
                    also_on: on,
                    out_of_date: why,
                } => {
                    (session, others, out_of_date) = (Some(id), same_name, why);
                    (last_active, also_on) = (at, on);
                }
            }
        }
        let mark = |key: &str| -> Result<Option<Mark>, String> {
            let raw = match &input[key] {
                Value::Null => return Ok(None),
                Value::String(raw) if raw.trim().is_empty() => return Ok(None),
                Value::String(raw) => raw.trim(),
                other => return Err(format!("`{key}` must be a string, not {other}")),
            };
            if let Ok(at) = ouro_arc::parse_iso8601_utc_ms(raw) {
                return Ok(Some(Mark::at(at)));
            }
            let named = store
                .moments_named(raw, session.as_deref())
                .map_err(|e| e.to_string())?;
            match &named[..] {
                [m] => Ok(Some(Mark {
                    at_ms: m.at_ms,
                    key: m.key.clone(),
                })),
                [] => Err(format!(
                    "`{key}` is `{raw}`, which is neither a time like 2026-12-22T00:13:00Z nor the \
                     id of a message here"
                )),
                _ => Err(format!(
                    "`{key}` is `{raw}`, an id {} messages share; name the `session` too",
                    named.len()
                )),
            }
        };
        let limit = match given(input, "limit") {
            None => PEEK_DEFAULT,
            Some(n) => n
                .as_u64()
                .ok_or_else(|| format!("`limit` must be a whole number above 0, not {n}"))?,
        };
        if let Some(session) = session.as_deref()
            && let Some(host) = self.host()
        {
            host.check_sends_soon(session, ouro_sandbox::alike())
                .map_err(|e| e.to_string())?;
        }
        let one = match &input["message"] {
            Value::Null => None,
            Value::String(id) => Some(id.trim()).filter(|id| !id.is_empty()),
            other => return Err(format!("`message` must be a string, not {other}")),
        };
        let mut moments = match one {
            Some(id) => vec![open_message(store, id, session.as_deref())?],
            None => store
                .timeline(&Span {
                    session: session.as_deref(),
                    since: mark("since")?,
                    until: mark("until")?,
                    own: false,
                    limit: Some(limit.saturating_add(1)),
                })
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|m| {
                    let hidden = m.is_hidden();
                    (m, hidden)
                })
                .collect(),
        };
        let more = moments.len() as u64 > limit;
        if more {
            moments.pop();
        }
        let now = self.clock.now_ms();
        let older = more.then(|| moments.last().map(|(m, _)| m.key.clone()));
        let own: Vec<bool> = moments
            .iter()
            .map(|(m, _)| m.session == ctx.session_id)
            .collect();
        let hides = one.is_none() && moments.iter().any(|(_, refused)| *refused);
        let entries: Vec<Value> = moments
            .into_iter()
            .map(|(m, refused)| {
                let sender = || labels.sender(&m.key, &m.session);
                let (kind, by) = match m.kind {
                    MomentKind::Sent => ("sent", Some(sender().to_string())),
                    MomentKind::Unconfirmed => ("unconfirmed", Some(sender().to_string())),
                    MomentKind::NotSent => ("not_sent", Some(sender().to_string())),
                    MomentKind::Steered => {
                        let from = sender();
                        let kind = match store
                            .refused_steer_read(&m.key)
                            .map_err(|e| e.to_string())?
                        {
                            Some(false) => "steer_undelivered",
                            Some(true) => "steer_delivered",
                            None if note_read(&self.bundle_root, store, &from.id, &m)? => {
                                "steer_delivered"
                            }
                            None => "steer_pending",
                        };
                        (kind, Some(from.to_string()))
                    }
                    MomentKind::Answered => ("answered", None),
                    MomentKind::Rested => ("rested", None),
                    MomentKind::Handed => (
                        "handed",
                        m.sender.map(|from| labels.session(&from).to_string()),
                    ),
                    MomentKind::Received => (
                        "received",
                        m.sender.map(|ext| {
                            let transport = m.session.split(':').next().unwrap_or_default();
                            labels.person(transport, &ext).unwrap_or(ext)
                        }),
                    ),
                };
                let text = self.redactor.redact(&m.text);
                let transport = m.session.split(':').next().unwrap_or_default();
                let sender = by.as_deref().filter(|_| m.kind == MomentKind::Received);
                let text = match sender.and_then(|who| outside::source(transport, who)) {
                    Some(from) => mark_outside(&from, &text),
                    None => text,
                };
                let mut entry = json!({
                    "at": crate::format_utc_iso8601(m.at_ms),
                    "kind": kind,
                    "id": m.message_id.unwrap_or(m.key),
                });
                // Before the text, so a result cut short still says it.
                if refused {
                    entry["refused"] = json!(true);
                }
                entry["text"] = json!(text);
                if let Some(by) = by {
                    entry["by"] = json!(by);
                }
                if session.is_none() {
                    entry["session"] = json!(m.session);
                    if let Some(chat) = labels.session(&m.session).name {
                        entry["chat"] = json!(chat);
                    }
                }
                Ok(entry)
            })
            .collect::<Result<_, String>>()?;
        let mut out = json!({"newest_first": entries});
        if hides {
            out["to_open"] = json!(
                "A model refused the entries marked `refused`, so their words are left out here. \
                 They are still stored: call this again with `message` set to an entry's `id` to \
                 read one. This turn may be refused for it too, so do anything else you owe first."
            );
        }
        let shown = out["newest_first"].as_array_mut().into_iter().flatten();
        // The chat itself keeps its working links.
        for (entry, _) in shown.zip(own).filter(|(_, own)| !own) {
            entry["text"] = ouro_core::redact::hide_link_keys_in(&entry["text"]);
        }
        let shown = out["newest_first"].as_array().into_iter().flatten();
        let kinds: BTreeSet<&str> = shown.filter_map(|m| m["kind"].as_str()).collect();
        let kinds: serde_json::Map<_, _> = kinds
            .into_iter()
            .filter_map(|kind| Some((kind.to_owned(), json!(kind_means(kind)?))))
            .collect();
        if !kinds.is_empty() {
            out["kinds"] = json!(kinds);
        }
        if out.to_string().contains(ouro_core::redact::LINK_KEY) {
            out["hidden"] = json!(crate::recent_exchange::WHOLE_LINK);
        }
        if let Some(why) = &out_of_date {
            out["out_of_date"] = json!(format!(
                "This is only what this machine has, so newer messages and notes may be missing: {why}."
            ));
        }
        let elsewhere = self
            .copies
            .get()
            .map(|c| c.session_machines())
            .unwrap_or_default();
        if asked.is_none() && !elsewhere.is_empty() {
            let names: Vec<&str> = elsewhere.iter().map(|o| o.name.as_str()).collect();
            out["covers"] = json!(format!(
                "This machine's sessions only. Name a session to read it on {}, or give only `on` for that machine's list.",
                names.join(" or ")
            ));
        }
        if let Some(copies) = self.copies.get()
            && asked.is_some()
            && !elsewhere.is_empty()
        {
            out["on"] = json!(copies.name());
        }
        if let Some(at) = last_active {
            out["last_active"] = json!(crate::format_utc_iso8601(at));
            out["also_on"] = json!(also_on);
        }
        if let Some(older) = older {
            // The whole next call, so its session and since aren't lost.
            out["older"] = input.clone();
            out["older"]["until"] = json!(older);
            // By id: a shared name may mean another session by then.
            if let Some(session) = &session {
                out["older"]["session"] = json!(session);
            }
            // The other may be the newest by then.
            if let Some(copies) = self.copies.get().filter(|_| last_active.is_some()) {
                out["older"]["on"] = json!(copies.name());
            }
        }
        if let Some(session) = &session {
            out["session"] = json!(session);
            if !others.is_empty() {
                out["same_name"] = json!(others);
            }
            if let Some(chat) = labels.session(session).name {
                out["chat"] = json!(chat);
            }
        }
        if session.is_none() {
            let others = running.iter().filter(|t| t.session_id != ctx.session_id);
            let others = others.map(|t| {
                json!({
                    "session": t.session_id,
                    "chat": labels.session(&t.session_id).name,
                    "for_s": now.saturating_sub(t.started_ms) / 1000,
                })
            });
            out["running"] = others.collect();
        }
        if let Some(session) = session.as_ref().filter(|_| out_of_date.is_none()) {
            out["running"] = running
                .iter()
                .find(|t| &t.session_id == session)
                .map_or(Value::Null, |t| {
                    json!({"for_s": now.saturating_sub(t.started_ms) / 1000, "steerable": t.steerable})
                });
        }
        Ok(out.to_string())
    }

    /// The turns running now, in any session.
    fn running(&self) -> Vec<ActiveTurn> {
        self.steering
            .as_ref()
            .map(|s| s.active(self.host().as_ref()))
            .unwrap_or_default()
    }

    fn peer_billing(&self) -> String {
        let host = self.host();
        let here = host.as_ref().is_some_and(|h| h.is_connected("a2a"));
        let copies = self.copies.get();
        let elsewhere = copies.is_some_and(|c| c.is_elsewhere(host.as_ref(), "a2a"));
        peers::billing_note(&self.bundle_root, self.store.as_deref(), here, elsewhere)
    }

    fn host(&self) -> Option<Host> {
        self.sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn with_mcp_tools(mut self, mcp_tools: Arc<McpClientTools>) -> Self {
        self.mcp_tools = Some(mcp_tools);
        self
    }

    pub fn with_runtime_info(mut self, info: RuntimeIntrospection) -> Self {
        self.runtime_info = info;
        self
    }

    /// Refuses, once, a message to a chat where another copy already sent these words, or may
    /// have sent something, and again when there is another such send. Not when this same send is
    /// `left` where it can still be asked about: making it again brings its receipt, whatever else
    /// went there. `left` is told whether one of them was this very call, by its key. Where one may
    /// have arrived, the chat itself is asked, and the agent told what it shows (#6455).
    fn repeated_by_a_copy(
        &self,
        copies: &Copies,
        ctx: &ToolContext,
        to: &Destination<'_>,
        (text, said): (&str, &str),
        (this, pending): (&str, Option<&str>),
        left: impl FnOnce(bool) -> Result<bool, String>,
    ) -> Result<Option<String>, String> {
        let (session, guest) = (&ctx.session_id, ctx.trust.is_guest());
        let (sense, chat) = (to.sense, to.conversation_id);
        let there = match pending {
            Some(key) => {
                copies.sent_elsewhere_skipping(session, guest, sense, chat, said, Some(key))
            }
            None => copies.sent_elsewhere(session, guest, sense, chat, said),
        };
        let Some(there) = there else {
            return Ok(None);
        };
        if left(there.keys.iter().any(|key| key == this))? {
            return Ok(None);
        }
        {
            let mut told = (self.told_sent.lock()).unwrap_or_else(PoisonError::into_inner);
            let again = told.iter().any(|(call, known)| {
                held_as(call, session, to, text, said)
                    && there.keys.iter().all(|key| known.contains(key))
            });
            if again {
                return Ok(None);
            }
            let held = format!("{}{}", held_at(to, text, said), text.trim());
            told.insert((session.to_string(), held), there.keys.clone());
        }
        let shown = there.unsure_since.and_then(|since| {
            let since = since.saturating_sub(CLOCKS_APART);
            self.host()?
                .said_in_chat(sense, chat, since, CHAT_READ_LIMIT)
        });
        // Before they are written as JSON, whose escapes could hide a secret from the redactor.
        let shown: Option<Vec<String>> =
            shown.map(|said| said.iter().map(|s| self.redactor.redact(s)).collect());
        let said = self.redactor.redact(said);
        Ok(Some(there.instead(&said, shown.as_deref(), guest)))
    }

    /// This message goes out now, so the next with its words is pointed out again.
    fn no_longer_held(&self, session: &str, to: &Destination<'_>, text: &str, said: &str) {
        let mut told = (self.told_sent.lock()).unwrap_or_else(PoisonError::into_inner);
        told.retain(|call, _| !held_as(call, session, to, text, said));
    }

    fn send_message(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        ctx.needs_friend("send_message")?;
        let tap = tapback(input)?;
        let result = self.dispatch_message(input, call_id, ctx, cancel, tap.as_ref())?;
        match tap {
            Some(tap) => tap.complete(input, result),
            None => Ok(result),
        }
    }

    fn dispatch_message(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
        tap: Option<&Tapback<'_>>,
    ) -> Result<String, String> {
        let to = destination(input)?;
        let (sense, conversation_id) = (to.sense, to.conversation_id);
        let text = match &input["text"] {
            Value::Null => "",
            Value::String(text) => text.as_str(),
            _ => return Err("`text` must be a string".into()),
        };
        let files = outbound_files(&input["attachments"])?;
        let message = ouro_core::waiting::sends_message(input);
        let action = action_id(ctx, call_id);
        if !files.is_empty() && ctx.trust < Trust::Family {
            return Err(format!(
                "`send_message` attachments read files on this machine, which needs Family trust; \
                 effective trust is {:?}. Send the text alone.",
                ctx.trust
            ));
        }
        let attachments = if files.is_empty() {
            Vec::new()
        } else {
            self.connected_host(sense)?
                .prepare_attachments(&files)
                .map_err(|e| e.to_string())?
        };
        let idempotency_key = match (message, tap) {
            (true, None) => self.send_message_key(&ctx.session_id, action, &to, text, &attachments),
            (_, Some(tap)) => {
                let files: Vec<_> = attachments
                    .iter()
                    .map(|f| (f.sha256.as_str(), f.name.as_str()))
                    .collect();
                let tool = if message { "send_message" } else { "react" };
                self.call_key(
                    tool,
                    &ctx.session_id,
                    action,
                    &tap.request(&to, text, &files),
                ) + Tapback::KEY_SUFFIX
            }
            (false, None) => {
                return Err("Give `text`, `attachments`, or `react` with `react_to`.".into());
            }
        };
        // One made for another machine (see `Daemon::call_for_another`) goes no further.
        let made_here = ctx.action_key.as_deref() != Some(call_id);
        // Another copy must know of a send to somebody outside the chat this turn answers before
        // it goes, whichever way it goes. One in that chat is checked by `before_own_send` alone.
        let elsewhere = made_here && message && !in_chat(&ctx.session_id, sense, conversation_id);
        let told = self.copies.get().filter(|_| elsewhere);
        let files: Vec<Value> = (attachments.iter().map(OutboundMedia::attachment_ref))
            .map(|file| json!(file))
            .collect();
        let said = sent_whole(text, &files);
        // Keep this separate from the iMessage binding: a tapback never owns a text send.
        let turn = if tap.is_some()
            && made_here
            && ctx.subagent_depth == 0
            && !ctx.approved
            && let Some(store) = self.store.as_deref()
        {
            bind_send_call(
                store,
                &ctx.session_id,
                call_id,
                input,
                &idempotency_key,
                TAPBACK_BINDING,
            )
            .map_err(|e| format!("could not save the tapback before sending: {e}"))?
        } else {
            None
        };
        // Set when another machine started this turn and nothing says whether it reacted: a second
        // tapback can take the first one off. A forwarded call carries it here.
        let mut keep_back = !made_here && input[KEEP_BACK] == true;
        let mut prepared = deed("send_message", input).into_owned();
        if !attachments.is_empty() {
            prepared["attachments"] = attachments
                .iter()
                .map(|m| json!({"name": m.name, "mime": m.mime, "sha256": m.sha256}))
                .collect();
        }
        let repeat_held = self
            .told_sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&(ctx.session_id.clone(), sent_content(&to, text)));
        if let Some(copies) = self.copies.get().filter(|_| made_here) {
            // One a turn here was given to say is said here, though a restart starts the call over.
            let host = self.host();
            if message
                && tap.is_none()
                && let Some(h) = host.as_ref()
                && h.was_handed(sense, &idempotency_key)
                    .map_err(|e| e.to_string())?
            {
                let mut receipt = handed_over(sense, conversation_id, ALREADY_HANDED);
                if let Some(host) = &host {
                    name_people(&mut receipt, host, ctx.trust, self.clock.now_ms());
                }
                return Ok(send_receipt(receipt, None));
            }
            let here = host.as_ref().is_some_and(|h| h.is_connected(sense));
            let input = prepared.clone();
            // Text begun here goes back to its own journal and keeps the busy peer's deadline.
            let begun_here = here
                && message
                && tap.is_some()
                && (repeat_held
                    || self.store.as_ref().is_some_and(|store| {
                        matches!(store.get_side_effect(&idempotency_key), Ok(Some(row))
                        if row.action == ouro_sense_sdk::method::OUTBOUND && row.receipt.is_none())
                    }));
            if tap.is_some() {
                if !begun_here
                    && let Some(previous) = copies
                        .previous_tapback(&ctx.session_id, &idempotency_key, &input)
                        .map_err(|why| For::SendMessage.blocked(why).why)?
                {
                    return Ok(previous);
                }
                if let Some(turn) = turn.as_deref() {
                    match copies.tapback_on_takeover(turn, ctx, &idempotency_key, &input, cancel) {
                        Takeover::Ours => {}
                        Takeover::Did(said) => return said,
                        Takeover::Unknown => keep_back = true,
                    }
                }
            }
            let carries = copies.carries(here, &ctx.session_id, &idempotency_key, &input);
            let only_tapback_kept = keep_back && !message;
            if only_tapback_kept && !here && !carries {
                return Err(TAPBACK_UNCONFIRMED.into());
            }
            if carries {
                // With its sense gone here, another copy may have taken the turn's message over.
                if message
                    && let Some(host) = &host
                    && !copies.may_be_out(&ctx.session_id, &idempotency_key, &input)
                {
                    host.before_own_send(cancel, sense, conversation_id)?;
                }
                let mut unannounced = None;
                if let Some(copies) = told {
                    let mut again = copies.announced(&idempotency_key);
                    if !again && tap.is_none() {
                        // A copy whose turn this one took over may have left this same call.
                        let (session, key) = (&ctx.session_id, &idempotency_key);
                        let left = |this| copies.was_left(session, key, &input, this, cancel);
                        if let Some(why) = self.repeated_by_a_copy(
                            copies,
                            ctx,
                            &to,
                            (text, &said),
                            (key, None),
                            left,
                        )? {
                            return Err(why);
                        }
                    }
                    let from = &ctx.session_id;
                    again |= copies.may_be_out(from, &idempotency_key, &input);
                    // It logs why it couldn't, and the send goes anyway.
                    unannounced = copies
                        .before_send(&idempotency_key, sense, conversation_id, from, text, &said)
                        .err()
                        .map(|why| self::unannounced(ctx.trust.is_guest(), &why));
                    still_stands(copies, ctx, &idempotency_key, again, cancel)?;
                    self.no_longer_held(&ctx.session_id, &to, text, &said);
                }
                let sent = copies.send_through_another(
                    For::SendMessage,
                    &ctx.session_id,
                    ctx.trust,
                    &idempotency_key,
                    &input,
                    &attachments,
                    keep_back,
                    cancel,
                );
                if let Some(copies) = told {
                    copies.after_send_elsewhere(&idempotency_key, &sent);
                }
                let sent = sent.map_err(|e| {
                    if only_tapback_kept && !e.why.contains(NO_REACTIONS) {
                        TAPBACK_UNCONFIRMED.into()
                    } else {
                        e.why
                    }
                })?;
                return match unannounced {
                    None => Ok(sent),
                    Some(why) => {
                        let receipt: serde_json::Map<String, Value> = serde_json::from_str(&sent)
                            .map_err(|e| {
                            format!("the message went out, but its receipt could not be read: {e}")
                        })?;
                        Ok(send_receipt(Value::Object(receipt), Some(why)))
                    }
                };
            }
        }
        // Only after the text went out, was handed over or waits for a busy agent. A tapback failure
        // must not turn that receipt into a failed send and invite a second copy of the text.
        let finish = |host: &Host,
                      mut receipt: Value,
                      unannounced: Option<String>|
         -> Result<String, String> {
            if let Some(tap) = tap {
                let dispatch = if made_here {
                    dispatch_id(&ctx.session_id, &idempotency_key)
                } else {
                    call_id.into()
                };
                let on = ReplyTo {
                    sense: sense.into(),
                    conversation_id: conversation_id.into(),
                    message_id: Some(tap.target.clone()),
                    in_reply_to: None,
                };
                let action = tap.action(&dispatch);
                let tried = tap
                    .tried(host.store(), &dispatch)
                    .map_err(|e| e.to_string())?;
                if matches!(tried, Some(Tried::On | Tried::Refused)) {
                    tap.replay(&mut receipt, tried);
                    if !message && tried == Some(Tried::Refused) {
                        return Err(format!("Tapback to {}: {NO_REACTIONS}", tap.target));
                    }
                    return Ok(send_receipt(receipt, unannounced));
                }
                let result = if !keep_back {
                    // One the chat can't take is refused before anything goes out.
                    host.react_to_message(&on, tap.name, &action)
                } else if host.refuses_reaction(&on, tap.name, &action) {
                    Err(NO_REACTIONS.into())
                } else {
                    Err(TAPBACK_UNCONFIRMED.into())
                };
                if !message && let Err(why) = &result {
                    return Err(format!("Tapback to {}: {why}", tap.target));
                }
                tap.note(&mut receipt, result);
            }
            Ok(send_receipt(receipt, unannounced))
        };
        let host = self.connected_host(sense)?;
        if made_here && message && tap.is_some() && self.copies.get().is_none() {
            if let Some(receipt) =
                text_receipt(host.store(), &prepared, &to, None, Some(&idempotency_key))
                    .map_err(|e| e.to_string())?
            {
                return finish(&host, receipt, None);
            }
            if text_was_handed(host.store(), &ctx.session_id, &idempotency_key, &to)
                .map_err(|e| e.to_string())?
            {
                return finish(
                    &host,
                    handed_over(sense, conversation_id, ALREADY_HANDED),
                    None,
                );
            }
            if !repeat_held
                && let Some(tap) = tap
                && tap
                    .tried(
                        host.store(),
                        &dispatch_id(&ctx.session_id, &idempotency_key),
                    )
                    .map_err(|e| e.to_string())?
                    .is_some()
            {
                return finish(&host, unconfirmed_text(&to), None);
            }
        }
        if !message {
            return finish(
                &host,
                json!({"sense":sense,"conversation_id":conversation_id}),
                None,
            );
        }
        // What a handed-off job, or a turn the daemon began by itself, has for a person's chat goes
        // in that chat, for its turn to say.
        // One an older version sent or handed over goes on as it began.
        let unsent = || -> ouro_arc::Result<bool> {
            Ok(host.store().get_side_effect(&idempotency_key)?.is_none()
                && !host.was_handed(sense, &idempotency_key)?)
        };
        let of_job = crate::heart::hand_off::of_job(host.store(), &ctx.session_id);
        let to_chat = if attachments.is_empty()
            && sense != receipts::PEERS
            && (of_job || crate::heart::began_by_itself(&ctx.session_id))
            && unsent().map_err(|e| e.to_string())?
        {
            let asked = crate::heart::hand_off::asked_in(
                host.store(),
                &ctx.session_id,
                sense,
                conversation_id,
            );
            let mut asked = asked.or_else(|| host.person_in(sense, conversation_id));
            if of_job && asked.is_none() {
                return Err(nobody_to_tell(sense, conversation_id));
            }
            if let Some((asked, id)) = asked.as_mut().zip(to.in_reply_to) {
                asked.transport_meta["reply_to"] = json!({"message_id": id});
            }
            asked
        } else {
            None
        };
        if to_chat.is_none()
            && sense == IMESSAGE_SENSE
            && made_here
            && ctx.subagent_depth == 0
            && !ctx.approved
        {
            bind_send_call(
                host.store(),
                &ctx.session_id,
                call_id,
                input,
                &idempotency_key,
                "",
            )
            .map_err(|e| format!("could not save the iMessage call before sending: {e}"))?;
        }
        // Another agent also gets what this turn ran before it wrote; a retry, what went first.
        let ran = (self.steering.as_ref())
            .filter(|_| sense == receipts::PEERS)
            .and_then(|steering| steering.ran(&ctx.session_id, cancel));
        let earlier = host.store().get_side_effect_and_payload(&idempotency_key);
        let earlier = earlier.ok().and_then(|(_, sent)| sent);
        let tried = earlier.is_some();
        let goes = earlier
            .and_then(|sent| sent.payload["text"].as_str().map(str::to_string))
            .or_else(|| ran.as_ref().map(|ran| receipts::with(text, ran)));
        let goes = goes.as_deref().unwrap_or(text);
        if attachments.is_empty()
            && !tried
            && !host.has_turn_answer(sense, conversation_id, goes)
            && !host
                .was_handed(sense, &idempotency_key)
                .map_err(|e| e.to_string())?
            && let Some((message_id, ago_ms)) = host.sent_already(
                sense,
                conversation_id,
                to.in_reply_to,
                goes,
                &idempotency_key,
            )
        {
            let call = (ctx.session_id.clone(), sent_content(&to, text));
            let mut told = (self.told_sent.lock()).unwrap_or_else(PoisonError::into_inner);
            // Cleared once the call passes every check below, so another refusal there doesn't
            // bring this one back.
            if told
                .get(&call)
                .is_none_or(|known| *known != [message_id.as_str()])
            {
                let age = ago_ms / 1000;
                let earlier = match A2aSubmission::from_receipt(&message_id)
                    .filter(|_| sense == "a2a")
                {
                    Some((A2aSubmission::Relay, _)) => format!(
                        "these exact words were queued by the relay {age}s ago (message {message_id}); that receipt does not say they arrived"
                    ),
                    Some((A2aSubmission::Receiver, _)) => format!(
                        "the receiver accepted these exact words {age}s ago (message {message_id})"
                    ),
                    None => format!(
                        "these exact words went to this chat {age}s ago (message {message_id}), so they have them"
                    ),
                };
                let note = format!(
                    "not sent yet: {earlier}. To send them again anyway, make the same call again."
                );
                told.insert(call, vec![message_id]);
                drop(told);
                return if tap.is_some() {
                    finish(
                        &host,
                        json!({"sense":sense,"conversation_id":conversation_id,"delivered":false,"text_error":note}),
                        None,
                    )
                } else {
                    Err(note)
                };
            }
        }
        let copies = told;
        let repeat_copies = if tap.is_some() {
            self.copies.get()
        } else {
            copies
        };
        if let Some(copies) = repeat_copies.filter(|_| !tried && message) {
            let key = &idempotency_key;
            let pending = input["forwarded_send_key"].as_str().filter(|original| {
                !made_here
                    && tap.is_some()
                    && crate::heart::copies::from_abroad(&ctx.session_id).is_some_and(|from| {
                        dispatch_id(from, original) == call_id
                            && key_is_of(original, input) == Some(true)
                    })
            });
            if let Some(why) =
                self.repeated_by_a_copy(copies, ctx, &to, (text, &said), (key, pending), |_| {
                    Ok(false)
                })?
            {
                return if tap.is_some() {
                    finish(
                        &host,
                        json!({"sense":sense,"conversation_id":conversation_id,"delivered":false,"text_error":why}),
                        None,
                    )
                } else {
                    Err(why)
                };
            }
        }
        {
            let content = sent_content(&to, text);
            let mut told = (self.told_sent.lock()).unwrap_or_else(PoisonError::into_inner);
            told.remove(&(ctx.session_id.clone(), content));
        }
        // One voice per chat: a message from any other session goes out through the turn running
        // there (see `Host::relay`). Files can't be handed over, so those are sent directly.
        if attachments.is_empty() {
            // The turn there would say it, and nothing checks a turn's own words against this.
            if sense == IMESSAGE_SENSE
                && !tried
                && !host.has_turn_answer(sense, conversation_id, goes)
                && let Some(why) = host.unsettled_repeat(conversation_id, to.in_reply_to, goes)?
            {
                return if tap.is_some() {
                    finish(
                        &host,
                        json!({"sense":sense,"conversation_id":conversation_id,"delivered":false,"text_error":why}),
                        None,
                    )
                } else {
                    Err(why)
                };
            }
        }
        // Before it is announced, so one refused here is never told of as on its way.
        if !tried {
            host.before_own_send(cancel, sense, conversation_id)?;
        }
        let again = tried || copies.is_some_and(|copies| copies.announced(&idempotency_key));
        let unannounced = copies.and_then(|copies| {
            let from = &ctx.session_id;
            let told =
                copies.before_send(&idempotency_key, sense, conversation_id, from, text, &said);
            (told.err()).map(|why| self::unannounced(ctx.trust.is_guest(), &why))
        });
        if let Some(copies) = copies {
            still_stands(copies, ctx, &idempotency_key, again, cancel)?;
            // Only now, so a warning doesn't have the same send pointed out twice.
            self.no_longer_held(&ctx.session_id, &to, text, &said);
        }
        if let Some(asked) = to_chat {
            let handed = host.put_in_chat(
                sense,
                &asked,
                (&ctx.session_id, ctx.trust),
                of_job
                    .then(|| crate::heart::hand_off::about_job_in(host.store(), &ctx.session_id))
                    .flatten(),
                &idempotency_key,
                text,
            );
            if let Some(copies) = copies {
                match &handed {
                    Ok(turn) => copies.after_handing(&idempotency_key, turn.clone()),
                    Err(_) => copies.after_send(&idempotency_key, true),
                }
            }
            handed?;
            let note = "it goes in that chat, and what's said there is decided there";
            let mut receipt = handed_over(sense, conversation_id, note);
            name_people(&mut receipt, &host, ctx.trust, self.clock.now_ms());
            return finish(&host, receipt, unannounced);
        }
        if attachments.is_empty() {
            let handed = Handed {
                from: &ctx.session_id,
                text: goes,
                in_reply_to: to.in_reply_to,
                key: &idempotency_key,
            };
            let relayed = host.relay(sense, conversation_id, &handed, ctx.trust);
            if let Some(copies) = copies {
                match &relayed {
                    Ok(Relayed::NoRunningTurn) => {}
                    Ok(_) => copies
                        .after_handing(&idempotency_key, host.handed_key(sense, &idempotency_key)),
                    Err(_) => copies.after_send(&idempotency_key, true),
                }
            }
            let note = match relayed? {
                Relayed::NoRunningTurn => None,
                Relayed::Handed => Some(
                    "the turn there says it, or it goes out as written; if left out, it comes back to you. Don't resend it",
                ),
                Relayed::AlreadyHanded => Some(ALREADY_HANDED),
            };
            if let Some(note) = note {
                let mut receipt = handed_over(sense, conversation_id, note);
                name_people(&mut receipt, &host, ctx.trust, self.clock.now_ms());
                return finish(&host, receipt, unannounced);
            }
        }
        if attachments.is_empty() && made_here {
            host.reserve_turn_answer(
                sense,
                conversation_id,
                &Handed {
                    from: &ctx.session_id,
                    text: goes,
                    in_reply_to: to.in_reply_to,
                    key: &idempotency_key,
                },
                cancel,
            )?;
        }
        let recorder = self.recorder();
        let result =
            if (made_here || tap.is_some()) && sense == receipts::PEERS && attachments.is_empty() {
                let turn = made_here
                    .then(|| {
                        host.mailbox_turn(cancel).or_else(|| {
                            let own = self.steering.as_ref()?.own();
                            let running = own.get(&ctx.session_id)?;
                            running.inbound_key.clone().filter(|_| {
                                running.transport == "scheduler"
                                    && running.token.shares_mailbox(cancel)
                            })
                        })
                    })
                    .flatten();
                let sender = if made_here {
                    ctx.session_id.as_str()
                } else {
                    crate::heart::copies::from_abroad(&ctx.session_id).unwrap_or(&ctx.session_id)
                };
                host.send_peer_message(
                    conversation_id,
                    to.in_reply_to,
                    goes,
                    &idempotency_key,
                    Some(PeerSender {
                        session: sender,
                        turn: turn.as_deref(),
                    }),
                )
                .and_then(|delivery| {
                    recorder.record_peer(
                        &host,
                        delivery,
                        goes,
                        &idempotency_key,
                        Some(&ctx.session_id),
                    )
                })
            } else {
                recorder
                    .send_through(&host, &idempotency_key, Some(&ctx.session_id), |host| {
                        // An approval continuation may not have saved this step yet. Its
                        // cancellation fence still shares the answering turn's mailbox.
                        if sense == IMESSAGE_SENSE
                            && made_here
                            && ctx.subagent_depth == 0
                            && let Some(turn) = host.mailbox_turn(cancel)
                        {
                            host.store()
                                .bind_imessage_turn(&turn, &idempotency_key)
                                .map_err(|e| {
                                    format!("could not save the iMessage turn before sending: {e}")
                                })?;
                        }
                        // To the peer it is answering, the files answer what it has read so far.
                        let answering = (made_here && sense == receipts::PEERS)
                            .then(|| host.mailbox_turn(cancel))
                            .flatten();
                        let (message_id, replayed) = match answering.as_deref() {
                            Some(turn) => host.send_peer_files(
                                conversation_id,
                                to.in_reply_to,
                                goes,
                                &attachments,
                                &idempotency_key,
                                PeerSender {
                                    session: &ctx.session_id,
                                    turn: Some(turn),
                                },
                            ),
                            None => host.send_proactive_with_receipt_in_chat(
                                sense,
                                conversation_id,
                                to.in_reply_to,
                                goes,
                                &attachments,
                                &idempotency_key,
                                (sense == "a2a").then(|| {
                                    if made_here {
                                        ctx.session_id.as_str()
                                    } else {
                                        crate::heart::copies::from_abroad(&ctx.session_id)
                                            .unwrap_or(&ctx.session_id)
                                    }
                                }),
                            ),
                        }?;
                        Ok(Sent {
                            said: sent_text(
                                text,
                                if text_only(sense, &message_id) {
                                    &[]
                                } else {
                                    &attachments
                                },
                            ),
                            message_id,
                            replayed,
                        })
                    })
                    .map(Delivery::Sent)
            };
        if let Some(copies) = copies {
            copies.after_send(&idempotency_key, result.is_err());
        }
        host.finish_direct_answer(sense, conversation_id, &idempotency_key);
        let result = result.map_err(|error| {
            // Only when it certainly didn't go out: "carry on another way" after a send that
            // may have would send it twice.
            let never_tried = !host.is_connected(sense)
                && matches!(host.store().get_side_effect(&idempotency_key), Ok(None));
            if never_tried {
                harness_gap(error)
            } else {
                error
            }
        });
        let sent = match result {
            Err(error) if tap.is_some() => {
                let mut receipt = json!({"sense":sense,"conversation_id":conversation_id,"delivered":false,"text_error":error});
                if host
                    .store()
                    .flag(&format!("refused:{idempotency_key}"))
                    .map_err(|e| e.to_string())?
                {
                    receipt["text_refused"] = json!(true);
                }
                return finish(&host, receipt, unannounced);
            }
            Err(error) => return Err(error),
            Ok(Delivery::Retrying(wait)) => return finish(&host, wait, unannounced),
            Ok(Delivery::Sent(sent)) => sent,
        };
        if !sent.replayed
            && sent.record == SessionRecord::SkippedCurrentSession
            && !text.trim().is_empty()
        {
            host.turn_wrote(&ctx.session_id);
        }
        let mut receipt = sent.receipt(sense, conversation_id);
        name_people(&mut receipt, &host, ctx.trust, self.clock.now_ms());
        // From the journal, so a retry says when it first went.
        let journaled = host.store().get_side_effect(&idempotency_key);
        if sent.confirmed
            && let Some(first) = journaled.ok().flatten().and_then(|row| row.receipt)
        {
            let at = if receipt["submission"].is_string() {
                "submitted_at"
            } else {
                "delivered_at"
            };
            receipt[at] = first["delivered_at"].clone();
        }
        if let Some((_, ran)) = goes.split_once(receipts::RAN_MARK) {
            receipt["they_see_you_ran"] = json!(ran.trim_end_matches(']'));
        }
        if !report_text_only(&mut receipt) && !attachments.is_empty() {
            receipt["attachments"] = attachments
                .iter()
                .map(|m| json!({"name": m.name, "mime": m.mime, "bytes": m.bytes, "sha256": m.sha256}))
                .collect();
        }
        finish(&host, receipt, unannounced)
    }

    pub(crate) fn sent_message_status(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> crate::Result<Value> {
        let missing = "Use the `message_id` from an A2A `send_message` receipt in the chat that sent it. A message handed to a turn does not yet have a send receipt.";
        let invalid = || crate::DaemonError::InvalidActionInput(missing.into());
        let id = input["message_id"].as_str().ok_or_else(invalid)?;
        let (submission, key) = A2aSubmission::from_receipt(id).ok_or_else(invalid)?;
        let original_session = key
            .strip_prefix("tool:send_message:")
            .and_then(|k| k.rsplit_once(':')?.0.rsplit_once(':'))
            .map(|(session, _)| session)
            .ok_or_else(invalid)?;
        let unknown = |why: String| {
            crate::DaemonError::MessageStatusUnknown(format!(
                "Receiver status unknown (submission: {}). {why}",
                submission.as_str()
            ))
        };
        let delegated = crate::heart::copies::from_abroad(original_session);
        let session = ctx.session_id.as_str();
        if session != original_session && Some(session) != delegated {
            return Err(invalid());
        }
        use ouro_sense_host::host::A2aSentStatusError;
        let host = self.host();
        let store = self
            .store
            .as_deref()
            .or_else(|| host.as_ref().map(Host::store))
            .ok_or_else(invalid)?;
        let legacy_sender = delegated.is_none().then_some(original_session);
        let local = Host::a2a_sent_receipt(store, id, session, legacy_sender);
        let status = match local {
            Ok(params) => host
                .ok_or_else(|| {
                    unknown(
                        "This machine's A2A sense is disconnected. Check again when it reconnects."
                            .into(),
                    )
                })?
                .a2a_sent_status(params)
                .map_err(unknown)?,
            Err(A2aSentStatusError::Unavailable(why)) => return Err(unknown(why)),
            Err(A2aSentStatusError::MissingReceipt) => {
                let recorded = store.a2a_sent_elsewhere(session, id)?.ok_or_else(invalid)?;
                let copies = self.copies.get().ok_or_else(|| {
                    unknown("The copy that sent this message cannot be reached.".into())
                })?;
                let answer = copies
                    .sent_message_status(&recorded, session, ctx.trust, input, cancel)
                    .map_err(unknown)?;
                return serde_json::from_str(&answer).map_err(|e| {
                    unknown(format!("The sending copy returned unreadable status: {e}"))
                });
            }
        };
        let Some(status) = status else {
            return Err(unknown("The receiver has no matching record for this sender at this address. It may not have received the message yet, or its record may no longer be here. Check again later; don't resend on this evidence.".into()));
        };
        let note = match status.state {
            A2aMessageState::Waiting => {
                "The receiver has the message and is waiting to try it again or start its first attempt."
            }
            A2aMessageState::Running => "The receiver records an attempt in progress.",
            A2aMessageState::Completed => {
                "The receiver finished handling the message. This does not confirm a reply or the requested work."
            }
            A2aMessageState::Abandoned => "The receiver stopped trying to handle the message.",
        };
        Ok(json!({
            "message_id": id,
            "submission": submission.as_str(),
            "state": status.state,
            "attempts": status.attempts,
            "elapsed_since_received_ms": status.elapsed_since_received_ms,
            "note": note,
        }))
    }

    /// The idempotency key of one `send_message` call, from what it sends: each file by content
    /// and name, the text, and the message it answers (see [`Self::call_key`]).
    fn send_message_key(
        &self,
        session_id: &str,
        call_id: &str,
        to: &Destination<'_>,
        text: &str,
        attachments: &[OutboundMedia],
    ) -> String {
        let mut sent = sent_content(to, text);
        for m in attachments {
            sent.push_str(&sent_file(&m.sha256, &m.name));
        }
        self.call_key("send_message", session_id, call_id, &sent)
    }

    /// The idempotency key of one call of `tool` that sends `content`. With a call id it is the
    /// same on every retry of that call, so a retry never sends twice; the digest of `content`
    /// keeps two different messages apart when a provider reuses fallback call ids (`call_0`)
    /// from turn to turn. Without a call id there is nothing to retry against, so the key is
    /// unique.
    fn call_key(&self, tool: &str, session_id: &str, call_id: &str, content: &str) -> String {
        match call_id.trim() {
            "" => {
                let once = format!("{}-{}", self.clock.now_ms(), random_hex(&OsRng, 8));
                retry_key(tool, session_id, &once, content)
            }
            id => retry_key(tool, session_id, id, content),
        }
    }

    /// The call that was put in the chat this turn talks in, and its key, when `input` is that one.
    fn call_put_here(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<(String, Value), String> {
        let to = input["to"].as_str().map(str::trim);
        let on = input["call_id"].as_str().filter(|on| !on.trim().is_empty());
        (self.host().filter(|_| ctx.subagent_depth == 0))
            .and_then(|host| host.call_put_to(cancel, to.filter(|_| on.is_none())))
            .ok_or_else(|| {
                format!(
                    "`voice_call` phones someone in your name, which needs Family trust or a call \
                     another of your sessions put in this chat; effective trust is {:?}",
                    ctx.trust
                )
            })
    }

    /// Phones `to` through the voice sense and waits to hear whether they picked up. The call
    /// itself runs as its own session, which the receipt names.
    fn voice_call(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let filled = |field: &str| {
            input[field]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        // The call another session put in this chat is made once: its key is that message's, whatever
        // the turn says in it and however often the turn is run. Somebody trusted less gets no other.
        let put = match self.call_put_here(input, ctx, cancel) {
            Err(why) if ctx.trust < Trust::Family => return Err(why),
            put => put
                .ok()
                .filter(|_| ctx.trust < Trust::Family || filled("call_id").is_none()),
        };
        let trust = ctx.trust.max(Trust::Family);
        if let Some(on) = filled("call_id") {
            let answer = filled("answer").map(|text| {
                // The same call to this tool, made again, gives the same answer.
                let id = action_id(ctx, call_id);
                let once = self.call_key("voice_call", &ctx.session_id, id, text);
                json!({"text": text, "once": once})
            });
            let call = put.map_or_else(|| Phoned::Call(on.into()), |(key, _)| Phoned::Key(key));
            return self.on_the_phone(call, answer, cancel);
        }
        let to = required_str(input, "to")?.trim();
        let to = (put.as_ref()).map_or(to, |(_, call)| call["to"].as_str().unwrap_or(to));
        let purpose = match &put {
            Some((_, call)) if ctx.trust < Trust::Family || filled("purpose").is_none() => {
                call["purpose"].as_str().unwrap_or_default()
            }
            _ => filled("purpose").unwrap_or_default(),
        };
        let named = filled("for");
        // Who was called and why, for the turn that hears them ring back. A call put here keeps
        // what it was put here for, so that it is the same call however the turn words it.
        let call = (put.as_ref()).map_or_else(
            || json!({"to": to, "purpose": purpose}),
            |(_, call)| call.clone(),
        );
        let content = phoned_by(&call);
        let key = put.as_ref().map(|(key, _)| key.clone()).unwrap_or_else(|| {
            let id = action_id(ctx, call_id);
            self.call_key("voice_call", &ctx.session_id, id, &content)
        });
        // One made for another machine goes no further, as with a message. An older machine gives no
        // opening.
        let made_here = ctx.action_key.as_deref() != Some(call_id);
        let opening = match made_here {
            true => required_str(input, "opening")?.trim(),
            false => input["opening"].as_str().unwrap_or_default().trim(),
        };
        let copies = self.copies.get().filter(|_| made_here);
        // Whom the call is for, which matters only on a number several people have.
        let named = match &put {
            Some((_, call)) => call["for"].as_str(),
            None => named,
        };
        let shared = (self.host()).and_then(|h| h.shared_line(to, named));
        let mut input = json!({
            "sense": VOICE_SENSE, "to": to, "purpose": call["purpose"], "opening": opening
        });
        if let Some(named) = named.filter(|_| shared.is_some()) {
            input["for"] = json!(named);
        }
        // Somebody with a chat is rung only from it, so that no two of the agent's sessions talk to
        // them at once. A call that already began goes on as it did.
        let begun = |host: &Host| -> ouro_arc::Result<bool> {
            Ok(host.store().get_side_effect(&key)?.is_some()
                || copies.is_some_and(|c| c.left_already(&ctx.session_id, &key, &input)))
        };
        let host = self.host().filter(|_| made_here);
        let before = host.as_ref().map(|h| h.put_before(&key)).transpose();
        if let Some((sense, chat)) = before.map_err(|e| e.to_string())?.flatten() {
            return Ok(handed_over(&sense, &chat, ALREADY_HANDED).to_string());
        }
        if let Some(host) = host.filter(|_| put.is_none())
            && !begun(&host).map_err(|e| e.to_string())?
            && let Some((sense, asked)) = host.chat_of(to, named, &ctx.session_id)?
        {
            let why = match purpose {
                "" => String::new(),
                why => format!("\nWhy: {why}"),
            };
            let call = json!({"to": to_dial(to), "purpose": purpose, "for": named});
            let shared = shared.map_or(String::new(), |shared| format!("{shared}\n"));
            let text = format!(
                "It wants to ring the person here, at {}. Nobody was rung. This was so at {}.\n\
                 {shared}First words: {opening}{why}\n\nWhether they're rung is decided here: ring them with \
                 `voice_call` in first words of your own, write to them instead, or leave it. If that session needs to know \
                 what came of it, tell it.",
                to_dial(to),
                ouro_arc::format_iso8601_utc(self.clock.now_ms()),
            );
            let from = (ctx.session_id.as_str(), ctx.trust);
            let goes = host.put_call_in_chat(&sense, &asked, from, &key, &text, call)?;
            let mut note =
                "nobody was rung: it goes in their chat, and whether to ring is decided there"
                    .to_string();
            if let Err(why) = goes {
                note += &format!(". It waits there for now, since {why}");
            }
            return Ok(handed_over(&sense, &asked.conversation_id, &note).to_string());
        }
        if let Some(copies) = copies {
            let here = self.host().is_some_and(|h| phones(&h));
            if copies.carries(here, &ctx.session_id, &key, &input) {
                return copies
                    .send_through_another(
                        For::VoiceCall,
                        &ctx.session_id,
                        trust,
                        &key,
                        &input,
                        &[],
                        false,
                        cancel,
                    )
                    .map_err(|e| e.why);
            }
        }
        let host = self.connected_host(VOICE_SENSE)?;
        if !phones(&host) {
            return Err(harness_gap(
                "the voice sense can't place calls right now: it isn't connected, its Twilio or OpenAI credentials are missing (`sense_status` shows its health), or it predates outbound calls",
            ));
        }
        // Written down first: the sense forgets the calls it placed when it restarts.
        let store = host.store();
        let digest = Sha256::digest(content.as_bytes());
        let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let attempt = SideEffectAttempt {
            idempotency_key: &key,
            action: "voice_call",
            digest: &digest,
            supports_idempotency: false,
            can_reconcile: false,
        };
        // The voice holds the call by itself only for somebody who stays with it, and another
        // machine's turn can't.
        let follows = made_here && host.offers(VOICE_SENSE, ActionName::VoiceFollow);
        let began =
            store.begin_side_effect_with_payload(&attempt, &call, None, self.clock.now_ms());
        let earlier = match began.map_err(|e| e.to_string())? {
            SideEffectWithPayloadOutcome::Started { .. } => None,
            SideEffectWithPayloadOutcome::Existing { record, .. } => Some(record),
            SideEffectWithPayloadOutcome::PayloadConflict { .. } => {
                return Err(
                    "the record of this call doesn't match it, so nobody was called".into(),
                );
            }
        };
        if let Some(earlier) = earlier {
            let Some(mut receipt) = earlier.receipt else {
                let unsure = "this call was tried before and nothing says how it ended; the phone may have rung";
                if !follows {
                    return Err(unsure.into());
                }
                // The voice may still be on it, or have its words. It is never dialed again.
                return self
                    .on_the_phone(Phoned::Key(key), None, cancel)
                    .map_err(|why| format!("{unsure}. Asked about it, the voice says: {why}"));
            };
            receipt["replayed"] = json!(true);
            return Ok(receipt.to_string());
        }
        // The voice knows nothing of who else may pick up unless it's told.
        let told = match &shared {
            Some(shared) => format!("{purpose}\n{shared}"),
            None => purpose.to_string(),
        };
        let mut args = json!({"to": to, "purpose": told.trim(), "opening": opening, "key": key});
        if follows {
            args["follow"] = json!(true);
        }
        if shared.is_some() {
            args["shared"] = json!(true);
        }
        let request = host
            .request_action(VOICE_SENSE, ActionName::VoicePlaceCall, args)
            .map_err(|e| {
                let _ = store.clear_side_effect(&key, self.clock.now_ms());
                e.to_string()
            })?;
        // On a lost connection the voice still has the call, which can be asked for by its key.
        let result = match follows {
            true => wait_while_connected(&host, &request, || false),
            false => host.wait_action_result(&request, VOICE_CALL_WAIT),
        };
        let now = self.clock.now_ms();
        let rang = match &result {
            Some(r) if r.status == ActionStatus::Ok => true,
            // A voice sense older than this daemon calls a dial that timed out retryable.
            Some(r) => (r.error.as_ref())
                .is_none_or(|e| [code::UNCONFIRMED, code::RETRYABLE].contains(&e.code)),
            None => true,
        };
        let _ = if rang {
            store.quarantine_side_effect(&key, now)
        } else {
            store.clear_side_effect(&key, now)
        };
        if result.is_none() && follows {
            return self
                .on_the_phone(Phoned::Key(key), None, cancel)
                .map_err(|why| format!("{why}. The phone may have rung, so don't call again."));
        }
        let result = result
            .ok_or("the voice sense didn't say within a minute whether the call went through; it may still be ringing, so don't call again: if they pick up, the call starts its own session")?;
        match (result.status, result.result) {
            (ActionStatus::Ok, Some(mut call)) => {
                let outcome = call["outcome"].as_str().unwrap_or("").to_string();
                let id = call["call_id"].as_str().unwrap_or("").to_string();
                if call["talks"] == true {
                    let mut questions = lock_questions(&self.phone_questions);
                    questions.insert(id.clone(), None);
                    drop(questions);
                    return self.on_the_phone(Phoned::Call(id), None, cancel);
                }
                call["note"] = json!(became_of(&outcome, &id));
                let _ = store.record_receipt(&key, &call, now);
                Ok(call.to_string())
            }
            (_, _) => Err(result
                .error
                .map(|e| e.message)
                .map(|why| match rang && made_here {
                    true => format!("{why}. The phone may have rung, so don't call again."),
                    false => why,
                })
                .unwrap_or_else(|| "the voice sense refused the call without a reason".into())),
        }
    }

    /// Stays with a call the voice holds by itself, until it asks something or is over. `answer` is
    /// for the question it asked last, or a note if it asked none.
    fn on_the_phone(
        &self,
        mut call: Phoned,
        mut answer: Option<Value>,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let _open = cancel.alive_while(Alive::WaitingFor("a phone call"));
        let host = self.connected_host(VOICE_SENSE)?;
        let questions = || lock_questions(&self.phone_questions);
        if let (Phoned::Call(id), Some(answer)) = (&call, &mut answer) {
            match questions().get(id) {
                Some(Some(question)) => answer["id"] = json!(question),
                Some(None) => answer["note"] = json!(true),
                // From before a restart: the voice knows what it is waiting for.
                None => {}
            }
        }
        let mut heard = Instant::now();
        loop {
            if cancel.is_cancelled() {
                let why = "stopped; the call goes on without you, and the voice ends it";
                return Err(call.named(why));
            }
            let mut args = match &call {
                Phoned::Call(id) => {
                    // Whoever writes meanwhile isn't kept waiting for the call to end. An answer
                    // goes first.
                    if answer.is_none() && cancel.has_steering() {
                        return Ok(json!({
                            "call_id": id,
                            "outcome": "on",
                            "note": "a message came for you, so read it. The call goes on by itself: stay with it again with `voice_call` {call_id}, or nobody answers what they ask",
                        })
                        .to_string());
                    }
                    json!({"call_id": id})
                }
                Phoned::Key(key) => json!({"key": key}),
            };
            cancel.beat();
            if let Some(answer) = &answer {
                args["answer"] = answer.clone();
            }
            let asked = host.request_action(VOICE_SENSE, ActionName::VoiceFollow, args);
            let done = asked.ok().and_then(|request| {
                wait_while_connected(&host, &request, || {
                    // Until the call has a name, there would be nothing to come back to.
                    let named = matches!(call, Phoned::Call(_));
                    cancel.is_cancelled() || (named && answer.is_none() && cancel.has_steering())
                })
            });
            let Some(done) = done else {
                if heard.elapsed() > VOICE_LOST {
                    let why = "the voice sense has stopped answering, so nothing says how the call is going; it may still be on, so don't call again";
                    return Err(call.named(why));
                }
                std::thread::sleep(PHONE_LOOK);
                continue;
            };
            heard = Instant::now();
            let news = match (done.result, done.error) {
                (Some(news), None) => news,
                (_, why) => {
                    let why = why.map(|e| e.message);
                    let why = why.unwrap_or_else(|| "the voice sense gave no reason".into());
                    return Err(call.named(&why));
                }
            };
            if let Some(id) = news["call_id"].as_str() {
                call = Phoned::Call(id.into());
            }
            let Phoned::Call(id) = &call else {
                return Err("the voice sense didn't say which call it is".into());
            };
            if answer.take().is_some() {
                questions().insert(id.clone(), None);
            }
            match news["news"].as_str() {
                Some("unanswered") => {
                    questions().remove(id);
                    let outcome = news["outcome"].as_str().unwrap_or_default();
                    let call = json!({
                        "call_id": id,
                        "to": news["to"],
                        "from": news["from"],
                        "outcome": outcome,
                        "note": became_of(outcome, id),
                    });
                    if let Some(key) = news["key"].as_str() {
                        let _ = host.store().record_receipt(key, &call, self.clock.now_ms());
                    }
                    return Ok(call.to_string());
                }
                Some("asks") => {
                    let question = news["question"]["id"].as_str().map(str::to_string);
                    questions().insert(id.clone(), question);
                    return Ok(json!({
                        "call_id": id,
                        "outcome": "asks",
                        "question": news["question"]["text"],
                        "said": news["said"],
                        "note": "they're on the line, waiting: answer with `voice_call` {call_id, answer}, and the voice tells them. If you can't, say so in `answer`",
                    })
                    .to_string());
                }
                Some("over") => {
                    questions().remove(id);
                    let mut over = json!({
                        "call_id": id,
                        "outcome": "over",
                        "said": news["said"],
                        "seconds": news["seconds"],
                        "ended_by": news["ended_by"],
                    });
                    if let Some(unheard) = news["unheard"].as_str().filter(|what| !what.is_empty())
                    {
                        over["note"] = json!(format!("they may not have heard {unheard}"));
                    }
                    if let Some(key) = news["key"].as_str() {
                        let _ = host.store().record_receipt(key, &over, self.clock.now_ms());
                    }
                    return Ok(over.to_string());
                }
                _ => {}
            }
        }
    }

    /// The sense host, for a send through `sense`.
    fn connected_host(&self, sense: &str) -> Result<Host, String> {
        self.host()
            .ok_or_else(|| harness_gap(format!("sense `{sense}` is not connected")))
    }

    fn arc_query(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_own("arc_query")?;
        let sql = input
            .get("sql")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let table = input
            .get("table")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if sql.is_some() && table.is_some() {
            return Err("pass either `sql` or `table`, not both".into());
        }
        if sql.is_none() && table.is_none() {
            return Err(format!(
                "pass `sql` (a read-only SELECT) or `table`. The tables are {}",
                *TABLES_IN_WORDS
            ));
        }

        let max_rows = match given(input, "limit") {
            None => DEFAULT_QUERY_MAX_ROWS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`limit` must be a positive integer".to_string())?;
                usize::try_from(raw)
                    .unwrap_or(MAX_QUERY_ROWS_CAP)
                    .min(MAX_QUERY_ROWS_CAP)
            }
        };
        let max_bytes = match given(input, "max_bytes") {
            None => DEFAULT_QUERY_MAX_BYTES,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`max_bytes` must be a positive integer".to_string())?;
                if raw < 1024 {
                    return Err("`max_bytes` must be at least 1024".into());
                }
                usize::try_from(raw)
                    .unwrap_or(MAX_QUERY_BYTES_CAP)
                    .min(MAX_QUERY_BYTES_CAP)
            }
        };
        let opts = QueryOptions {
            max_rows,
            max_bytes,
        };

        let db_path = ouro_arc::bundle_db_path(&self.bundle_root);
        if !db_path.is_file() {
            return Ok(json!({
                "exists": false,
                "columns": [],
                "rows": [],
                "row_count": 0,
                "truncated": false,
                "truncation_reason": null,
            })
            .to_string());
        }

        let result = if let Some(raw_sql) = sql {
            query_readonly_sql(&db_path, raw_sql, opts).map_err(|e| e.to_string())?
        } else if let Some(tbl) = table {
            let offset = match input.get("offset") {
                None | Some(Value::Null) => 0usize,
                Some(v) => {
                    let raw = v
                        .as_u64()
                        .ok_or_else(|| "`offset` must be a non-negative integer".to_string())?;
                    usize::try_from(raw).unwrap_or(usize::MAX)
                }
            };
            let opt_str = |k: &str| {
                input
                    .get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let filter = TableLookupFilter {
                id: opt_str("id"),
                lane: opt_str("lane"),
                kind: opt_str("kind"),
                day: opt_str("day"),
                status: opt_str("status"),
                offset,
            };
            query_readonly_table(&db_path, tbl, &filter, opts).map_err(|e| e.to_string())?
        } else {
            return Err("either `sql` or `table` is required".into());
        };

        let raw_json = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        let scrubbed = self.redactor.redact_value(&raw_json);
        let mut shown = self.redactor.redact_elsewhere(&scrubbed.to_string());
        if shown.contains(ouro_core::redact::LINK_KEY)
            && let Ok(Value::Object(mut out)) = serde_json::from_str(&shown)
        {
            out.insert(
                "hidden".into(),
                json!(crate::recent_exchange::WHOLE_LINK_IN_RECORD),
            );
            shown = Value::Object(out).to_string();
        }
        Ok(shown)
    }

    fn sense_status(&self, ctx: &ToolContext) -> Result<String, String> {
        let host = self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let sock_path = crate::sense_bridge::default_sense_socket_path(&self.bundle_root);
        let socket_present = sock_path.exists();

        let (paused, sense_paused_map): (bool, BTreeMap<String, bool>) = match &self.store {
            Some(store) => {
                let p = store.flag("paused").unwrap_or(false);
                let mut per = BTreeMap::new();
                for name in self.runtime_info.configured_senses.keys() {
                    let sp = p || store.flag(&format!("paused:{name}")).unwrap_or(false);
                    per.insert(name.clone(), sp);
                }
                (p, per)
            }
            None => (false, BTreeMap::new()),
        };

        let copies = self.copies.get();
        let elsewhere = copies.map(|c| c.senses_elsewhere()).unwrap_or_default();
        let mut sense_entries = Vec::new();
        for (name, enabled) in &self.runtime_info.configured_senses {
            let connected = host.as_ref().is_some_and(|h| h.is_connected(name));
            let health_report = host.as_ref().and_then(|h| h.health(name));
            let health = health_report.as_ref().map(|h| {
                json!({
                    "status": h.status,
                    "detail": h.detail.as_deref().map(|d| self.redactor.redact(d)),
                })
            });
            let status = if let Some(h) = &health_report {
                serde_json::to_value(h.status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "running".into())
            } else if connected {
                "connected".into()
            } else if *enabled {
                "configured".into()
            } else {
                "disabled".into()
            };
            let vouches = host
                .as_ref()
                .is_some_and(|h| h.offers(name, ActionName::PersonVouch));
            let most_trust = host.as_ref().and_then(|h| h.most_trust(name));
            sense_entries.push(json!({
                "id": name,
                "let_in": ouro_sense_host::identity::let_in(name, vouches),
                "most_trust": most_trust.map(Trust::as_str),
                "carried_by": self_facts::carried_by(name, &self.bundle_root),
                "enabled": enabled,
                "connected": connected,
                "status": status,
                "connected_on": elsewhere.get(name),
                "paused": sense_paused_map.get(name).copied().unwrap_or(paused),
                "health": health,
            }));
        }

        let mcp_snapshot = self
            .mcp_tools
            .as_ref()
            .map(|m| m.status_snapshot())
            .unwrap_or_else(|| {
                json!({
                    "configured": 0,
                    "connected": 0,
                    "failed": 0,
                    "attempted": false,
                    "servers": [],
                    "diagnostics": [],
                })
            });

        let db_path = ouro_arc::bundle_db_path(&self.bundle_root);
        let db_stats = inspect_db_stats(&db_path)
            .ok()
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or_else(|| {
                json!({
                    "path": db_path.display().to_string(),
                    "exists": db_path.is_file(),
                    "size_bytes": 0,
                    "wal_bytes": 0,
                    "tables": {},
                })
            });

        let agent = if self.runtime_info.agent_name.is_empty() {
            ctx.bundle_id.clone()
        } else {
            self.runtime_info.agent_name.clone()
        };
        let lanes = self.runtime_info.lanes.as_ref();
        let guest = ctx.trust.is_guest();
        let mut payload = json!({
            "engine": {"name": ENGINE_NAME, "version": ENGINE_VERSION},
            "agent": agent,
            "session": {
                "session_id": ctx.session_id,
                "sense": infer_session_sense(&ctx.session_id),
                "effective_trust": ctx.trust.as_str(),
                "subagent_depth": ctx.subagent_depth,
            },
            "lanes": lanes.map(LanesNow::report),
            "who_can_reach_you": self_facts::who_can_reach(&PolicyEngine::default()),
            "where_it_goes": self_facts::where_it_goes(
                &self.bundle_root,
                lanes,
                self.clock.now_ms(),
                guest,
            ),
            "senses": {
                "paused": paused,
                "socket_path": sock_path.display().to_string(),
                "socket_present": socket_present,
                "host_attached": host.is_some(),
                "entries": sense_entries,
            },
            "mcp_servers": mcp_snapshot,
            "friction": crate::nerves::friction::Backlog::scan(&self.bundle_root).summary(),
            "database": db_stats,
        });
        if guest {
            without_private_details(&mut payload);
        }
        let scrubbed = self.redactor.redact_value(&payload);
        Ok(self.redactor.redact(&scrubbed.to_string()))
    }

    fn friction_receipt(&self, mut result: Value) -> String {
        if result["issue"]["url"].is_string() {
            if let Some(fields) = result.as_object_mut() {
                fields.remove("issue_url");
            }
            if result["ownership"] == "unclaimed" {
                result["receipt"] =
                    json!("Nobody has accepted locally. See issue.claim for the repository claim.");
            }
        }
        if let Some(store) = &self.store
            && let Some(fp) = result["fingerprint"].as_str()
            && let Some(since) = result["open_since_ms"].as_u64()
        {
            match crate::proprioception::inner::fix::friction_repair(store, fp, since) {
                Ok(Some(action)) => result["diagnosis"] = json!(action),
                Ok(None) => {}
                Err(_) => {
                    result["diagnosis"] = json!(
                        "Could not check for a prior diagnosis. Check habit_receipts before starting work."
                    )
                }
            }
        }
        self.redactor.redact_value(&result).to_string()
    }

    fn family_board(&self, ctx: &ToolContext) -> bool {
        ctx.trust == Trust::Family
            && ctx.subagent_depth == 0
            && !ctx.session_id.trim().is_empty()
            && self
                .steering
                .as_ref()
                .is_some_and(|s| s.whole(&ctx.session_id))
    }

    fn report_friction(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("report_friction")?;
        let machine = self
            .store
            .as_ref()
            .filter(|_| self.family_board(ctx))
            .and_then(|s| s.machine());
        let now = self.clock.now_ms();
        let desk = || self.desk_home.as_ref().and_then(|home| home());
        let text = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        if let Some(id) = text("accept").or(text("check")) {
            let machine = machine.ok_or("Check or accept on the original machine in a top-level session where only Family reads the now board.")?;
            let given = input.as_object().into_iter().flatten();
            if given.filter(|(_, value)| !blank_field(value)).count() != 1 {
                return Err(
                    "Send only `check` or `accept` with the offer id, separate from a new report."
                        .into(),
                );
            }
            let taking = text("accept").is_some();
            let mut result = crate::nerves::friction::respond(
                &self.bundle_root,
                &machine,
                id,
                taking.then_some(ctx.session_id.as_str()),
                now,
            )?;
            if let Some(url) = result["issue_url"].as_str() {
                result["issue"] = friction_issue::check(desk().as_deref(), url);
            } else if let Some(issue) =
                friction_issue::returned(&self.bundle_root, &mut result, desk().as_deref())
            {
                result["issue"] = issue;
            } else if let Some(issue) = friction_issue::pending(&self.bundle_root, &result) {
                result["issue"] = issue;
            }
            return Ok(self.friction_receipt(result));
        }
        let component = text("component").ok_or("`component` (non-empty string) is required")?;
        let severity = text("severity")
            .map(str::to_ascii_lowercase)
            .filter(|s| crate::nerves::friction::severity_rank(s).is_some())
            .ok_or("`severity` must be one of `low`, `medium`, `high`, or `critical`")?;
        let report = crate::nerves::friction::Report {
            component: self.redactor.redact(component),
            severity,
            symptom: self
                .redactor
                .redact(text("symptom").ok_or("`symptom` (non-empty string) is required")?),
            fingerprint: text("fingerprint").map(|s| self.redactor.redact(s)),
            evidence: text("evidence").map(|s| self.redactor.redact(s)),
            suggested_fix: text("suggested_fix").map(|s| self.redactor.redact(s)),
            board: machine.map(|machine| crate::nerves::friction::BoardOffer {
                machine,
                title: match text("board_title") {
                    Some(title) => ouro_mind::now::gist(&self.redactor.redact_elsewhere(title)),
                    None => match component.split(':').next() {
                        Some("tool") => "Tool problem",
                        Some("mcp") => "MCP problem",
                        Some("sense") => "Sense problem",
                        Some("skill") => "Skill problem",
                        Some("env") => "Environment problem",
                        _ => "Reported problem",
                    }
                    .into(),
                },
            }),
        };
        let mut result =
            crate::nerves::friction::record(&self.bundle_root, report, &ctx.session_id, now)?;
        let mut issue = match (text("public_title"), text("public_body")) {
            (Some(title), Some(body)) if result["offer"].is_string() => {
                if self.redactor.redact(title) != title || self.redactor.redact(body) != body {
                    friction_issue::local("Remove secrets from public_title and public_body.")
                } else {
                    let text = friction_issue::Text {
                        product: friction_issue::product(component, &self.builtins),
                        title,
                        body,
                    };
                    let now_ms = || self.clock.now_ms();
                    friction_issue::file(&self.bundle_root, &result, &desk, &now_ms, Some(text))
                }
            }
            (Some(_), Some(_)) => friction_issue::local(
                "Use a top-level Family-only session on the machine offering this problem.",
            ),
            _ => friction_issue::pending(&self.bundle_root, &result).unwrap_or_else(|| {
                friction_issue::local("To file publicly, supply both public_title and public_body.")
            }),
        };
        if issue["url"].is_string() {
            result.as_object_mut().map(|r| r.remove("linked_issue"));
        } else if let Some(earlier) =
            friction_issue::returned(&self.bundle_root, &mut result, desk().as_deref())
        {
            if earlier["url"].is_string() {
                issue = earlier;
            } else {
                let note = [&issue["note"], &earlier["note"]].map(|n| n.as_str().unwrap_or(""));
                issue["note"] = json!(note.join(" "));
            }
        }
        // A slow or failed lookup must never lose an already confirmed issue link.
        if let Some(url) = issue["url"].as_str()
            && issue["claim"].is_null()
        {
            let checked = friction_issue::check(desk().as_deref(), url);
            if let (Some(issue), Value::Object(fields)) = (issue.as_object_mut(), checked) {
                issue.extend(fields);
            }
        }
        result["issue"] = issue;
        Ok(self.friction_receipt(result))
    }

    fn resolve_friction(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_friend("resolve_friction")?;
        let fingerprints: Vec<String> = input
            .get("fingerprints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .ok_or_else(|| {
                "`fingerprints` (non-empty array of record fingerprints) is required".to_string()
            })?;
        let status = input.get("status").and_then(Value::as_str).unwrap_or("");
        let resolution = input
            .get("resolution")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "`resolution` is required: name the fix, or link the issue, pull request or task \
                 that tracks it"
                    .to_string()
            })?;
        let resolution = self.redactor.redact(resolution);
        crate::nerves::friction::close(
            &self.bundle_root,
            &fingerprints,
            status,
            &resolution,
            self.clock.now_ms(),
        )
        .map(|v| v.to_string())
    }

    /// Appends `text` to a diary or friend file, once it is kept which chat it is from. A line
    /// whose place can't be kept is saved all the same, and has none.
    fn note_down(
        &self,
        ctx: &ToolContext,
        kind: DeskKind,
        name: &str,
        text: &str,
    ) -> Result<String, String> {
        // A place is kept only for a line that will be there.
        DeskRecord::check_name(name).map_err(|e| e.to_string())?;
        if let Some(store) = &self.store {
            let source = store.tool_source(ctx, self.clock.now_ms());
            // Kept for the line as the file will have it, and before the fence below, which holds
            // the database.
            let hidden = store.hide_chat_text(text).map_err(|e| e.to_string())?;
            if store.keep_line_sources(&hidden, &source).is_ok()
                && let Some(hook) = &self.on_arc_write
            {
                hook();
            }
        }
        ouro_arc::with_hidden_history(&self.bundle_root.join("state"), text, |hidden| {
            self.desk.append(kind, name, hidden)
        })
        .map_err(|e| e.to_string())?
        .map(|p| format!("appended to {}", p.display()))
        .map_err(|e| e.to_string())
    }

    /// A note that starts with its day, today's unless it names one, so a search can tell its age.
    fn dated(&self, text: &str) -> String {
        let first = text.lines().next().unwrap_or_default();
        if dated_lines("", first, u64::MAX).any(|(at_ms, _)| at_ms < u64::MAX) {
            return text.to_string();
        }
        let note = text.trim_start().trim_start_matches("- ");
        format!("- {}: {note}", day_from_ms(self.clock.now_ms()))
    }

    /// Searches `desk/_record/diary`, `desk/_record/notes`, and live `arc` records, newest first.
    /// `could_not_read` names those that couldn't be read, so the matches have nothing of theirs.
    pub fn search(&self, query: &str) -> Value {
        let needle = query.trim().to_ascii_lowercase();
        let hit = |text: &str| !needle.is_empty() && text.to_ascii_lowercase().contains(&needle);
        // (day, source, line, text): sorting backwards puts the last line of the last day first.
        let mut found: Vec<(String, String, usize, String)> = Vec::new();
        // What can't be read must not look like nothing found.
        let mut unread: Vec<String> = Vec::new();
        for (kind, label) in [(DeskKind::Diary, "diary"), (DeskKind::Notes, "notes")] {
            let entries = self.desk.entries(kind).unwrap_or_else(|_| {
                unread.push(format!("desk/{label}"));
                Vec::new()
            });
            for entry in entries {
                let file_ms = record_file_ms(&entry.name, &entry.path).unwrap_or(0);
                let lines = dated_lines(&entry.name, &entry.content, file_ms).enumerate();
                for (idx, (at_ms, line)) in lines.filter(|(_, (_, line))| hit(line)) {
                    let source = format!("desk/{label}/{}", entry.name);
                    found.push((day_from_ms(at_ms), source, idx + 1, line.to_string()));
                }
            }
        }
        let opened;
        let store = match &self.store {
            Some(s) => Some(s.as_ref()),
            None if ouro_arc::bundle_db_path(&self.bundle_root).exists() => {
                opened = ArcStore::open_bundle(&self.bundle_root).ok();
                if opened.is_none() {
                    unread.push("arc".into());
                }
                opened.as_ref()
            }
            None => None,
        };
        for kind in [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_EPISODES] {
            let records = store.map_or_else(|| Ok(Vec::new()), |s| s.list(kind));
            let records = records.unwrap_or_else(|_| {
                unread.push(format!("arc/{kind}"));
                Vec::new()
            });
            for r in records {
                let body = r.body.to_string();
                if hit(&r.id) || hit(&body) {
                    let day = record_time_ms(&r.body).map_or_else(String::new, day_from_ms);
                    found.push((day, format!("arc/{kind}/{}", r.id), 0, body));
                }
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        let truncated = found.len() > MAX_SEARCH_MATCHES;
        let matches: Vec<Value> = found
            .into_iter()
            // told: `truncated` in the answer
            .take(MAX_SEARCH_MATCHES)
            .map(|(day, source, line, text)| {
                // A record can quote what another session said; the desk is the agent's own words.
                let text = match source.starts_with("arc/") {
                    true => self.redactor.redact_elsewhere(&text),
                    false => self.redactor.redact(&text),
                };
                let snippet = ouro_core::cut::cut(&text, 240);
                let mut found = json!({"date": day, "source": source, "snippet": snippet});
                if line > 0 {
                    found["line"] = json!(line);
                }
                found
            })
            .collect();
        let hidden = matches.iter().any(|m| {
            m["snippet"]
                .as_str()
                .is_some_and(|text| text.contains(ouro_core::redact::LINK_KEY))
        });
        let mut out = json!({"query": query, "matches": matches, "truncated": truncated});
        if hidden {
            out["hidden"] = json!(crate::recent_exchange::WHOLE_LINK_IN_RECORD);
        }
        if !unread.is_empty() {
            out["could_not_read"] = json!(unread);
        }
        out
    }
}

/// What tells a repeat of this call: the key from what caused the turn, which another copy of
/// the agent on the same message gets too, else the call's own id.
pub(crate) fn action_id<'a>(ctx: &'a ToolContext, call_id: &'a str) -> &'a str {
    ctx.action_key.as_deref().unwrap_or(call_id)
}

/// What `peek_session` says beside its entries about a `kind` that doesn't explain itself.
fn kind_means(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "sent" => "yours, from the session in `by`",
        "handed" => "yours, for that chat's turn to say",
        "answered" => "your reply to a terminal or developer tool",
        "unconfirmed" => "yours, and may have arrived",
        "not_sent" => "yours, and reached nobody",
        "rested" => "why you stayed silent",
        "steer_delivered" => "a note of yours its turn read",
        _ => return None,
    })
}

impl ToolExecutor for DaemonTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            moments::descriptor(),
            ToolDescriptor::new(
                "desk_record_write",
                "Append a dated entry to today's diary under `desk/_record/diary/` and return the file path. Earlier lines are kept.",
                json!({
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": {"type": "string", "description": "Markdown text to append to today's diary file."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "friend_note_write",
                "Append a note about one person, dated today unless it starts with a date, to `desk/_record/notes/friend-<friend>.md` and return the file path. Earlier notes are kept.",
                json!({
                    "type": "object",
                    "required": ["friend", "text"],
                    "properties": {
                        "friend": {"type": "string", "description": "Plain friend identifier or slug without path separators."},
                        "text": {"type": "string", "description": "Markdown note to append for this friend."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "desk_search",
                "Case-insensitive exact substring search across `desk/_record/diary/`, `desk/_record/notes/` and the typed records in `state/ouro.db`. Returns up to 50 redacted snippets, newest first, each with its `date` and where it came from. For how something stands now (an app, a pull request, a release), check its live source, such as App Store Connect, `gh` or CI; this is history. Needs Own or Family trust.",
                json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {"type": "string", "description": "Case-insensitive keyword or phrase to search for."}
                    }
                }),
            )
            .with_effect(Effect::Read, false)
            .refusing_guests(),
            ToolDescriptor::new(
                "arc_query",
                "Query `state/ouro.db`, read-only, secrets redacted. JSON fields and aliases `ts`, `sense`, `session_id` are columns: `SELECT received_at, sense, conversation_id, text, answer FROM inbound_journal`. Null `answer` means unrecorded, not proof of no reply; older answers aren't backfilled. `read_as` says where rows came from. For word search use `look_up`. Before reporting app state, check newest `flight_events` rows whose `body` holds `appstore <app> appStoreVersion`, or `appstore <app> build` for TestFlight. Own or Family trust.",
                json!({
                    "type": "object",
                    "properties": {
                        "sql": {"type": "string", "description": "One read-only statement. What you sent: `SELECT created_at, sense, conversation_id, text FROM side_effect_journal WHERE kind = 'sense.outbound'`. Background commands: `SELECT command, status, exit_code FROM jobs`. Mutually exclusive with `table`."},
                        "table": {"type": "string", "description": format!("A table to read whole rows from: {}. For recent warnings, turn boundaries and how long chat, scheduled and command turns took to get ready (`preparation`; its `host` step is waiting for a model, checking the sender, reading attachments and, on Windows, a foreground command in the session; `friends` is telling the friends server, and starting the MCP servers for it; `command` is waiting for the turn's own command that went on through a restart, and ending those of turns that are over; `notes` is what was left to wait for your other machines' notes, read beside the steps before it, and `notes_read` splits the whole read: when it `ended` as `failed`, `gave_up` or `remote_away`, you may have lacked the newest; `evidence` is finding out who wrote, what you owe and what limits people set, and `evidence_parts` splits that: its `picture_ms` and, in a group, `roster_ms` are waiting for the friends server; without a roster to tell, that goes on beside the steps before it, so `picture_ms` can be longer than `evidence`), read `daemon_events` (newest first, matched by `turn_id`). What happened in a turn says which, in which chat (`session_id`) and how many milliseconds in (`turn_ms`). It also says whether a chat had to wait so long that a short word was asked for (`first_word_due`), and whose words reached them first: `first_word_from_word_step`, `first_word_from_turn` (any other step's) or `first_word_none`. Its `word_request` says in `request` how long that request waited for its first byte and how much of the chat it read from the prompt cache. An answer that ends the turn counts once it is written; its delivery isn't checked. `first_request_asked` is when the request that was running when that word fell due was asked, and the other `first_request_` row written with it what became of it: `answered` (it began to, wanted or not), `rested` (`rest` or NO_REPLY was all the turn read of it), `stopped` (the model's service blocked it, even after its first words), `failed` (likewise), `said_nothing`, or `let_go_` and why (`let_go_turn_went_on` is also a stop by the person). For when a safety check blocked a model, read `arc_records` with kind `model_blocks`. Mutually exclusive with `sql`.", QUERYABLE_TABLES.join(", "))},
                        "id": {"type": "string", "description": "With `table`: only the row with this id."},
                        "lane": {"type": "string", "enum": ["outward", "inner"], "description": "With `table`: only rows in this lane (`obligations`)."},
                        "kind": {"type": "string", "description": "With `table`: only rows of this kind."},
                        "day": {"type": "string", "description": "With `table`: only rows from this `YYYY-MM-DD` day (`flight_events`)."},
                        "status": {"type": "string", "description": "With `table`: only rows with this status."},
                        "offset": {"type": "integer", "minimum": 0, "description": "Optional row offset for structured `table` lookup pagination (default 0)."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_QUERY_ROWS_CAP, "description": "Maximum rows to return (default 100, capped at 500)."},
                        "max_bytes": {"type": "integer", "minimum": 1024, "maximum": MAX_QUERY_BYTES_CAP, "description": "Maximum serialized row payload bytes (default 65536, capped at 131072)."}
                    }
                }),
            )
            .with_outside("your own records, which quote other people")
            .with_effect(Effect::Read, false)
            .refusing_guests(),
            ToolDescriptor::new(
                "costs",
                "What your model calls cost today and this month: how many, their tokens and the list price in US dollars, by job (a habit, a scheduled task, a chat), by account and by model. Look here when someone asks what you cost or what used the allowance, before you move work to another model, and after a `cost jump` or `cost so far` line. Money or tokens nobody knows say `unknown`. For single calls, or longer ago (92 days are kept), query `model_calls` with `arc_query`. Own or Family trust.",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            )
            .with_effect(Effect::Read, false)
            .refusing_guests(),
            ToolDescriptor::new(
                "sense_status",
                "Look here before you say who can reach you, what someone could make you do, where what's said to you goes or whether it's backed up. Live daemon state as JSON: who can start a turn and what each trust may do (`who_can_reach_you`), which companies and copies a chat reaches (`where_it_goes`), senses with who they let in and their health, pause switches, MCP servers, plugins and skills, this session's sense and trust, model lanes, friction backlog and `state/ouro.db` size. `not_known` lists what it can't tell: say so. Secrets are redacted; below Own trust, no paths, machines, lanes or counts.",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "report_friction",
                "Report a problem with component, severity and symptom. Repeats count again or reopen it. A top-level Family-only session also offers it on the private now board. To file publicly with the broken product's team, add both public_title and public_body. Only those words go to the issue. The receipt distinguishes the repository claim from local acceptance. Send just `check` with the offer id to check both, or just `accept` to take it locally. Close with resolve_friction.",
                json!({
                    "type": "object",
                    "properties": {
                        "check": {"type": "string", "description": "Offer id from the now board or receipt. Returns the local file and ownership without adding an occurrence."},
                        "accept": {"type": "string", "description": "Offer id you are taking responsibility for in this session. Does not replace another worker."},
                        "board_title": {"type": "string", "description": "Optional short, non-private name to show on the Family board. Otherwise only the type of problem is shown."},
                        "component": {"type": "string", "description": "Name what's broken, not what ran it. Use `ouroboros` for the harness (also `tool:shell`, `sense:teams`, `doctor`), `desk` for Desk's tools, skills or guard, or the tool name such as `shepherd` or `housesitter`. Personal scripts, habits and outside products stay local."},
                        "public_title": {"type": "string", "description": "Optional stable, public issue title. Desk looks for an open issue with this title for that tool."},
                        "public_body": {"type": "string", "description": "Write a separate public description and reproduction. Leave out people's words, names, paths, private links and secrets. Omit to keep the report private."},
                        "severity": {"type": "string", "enum": ["low", "medium", "high", "critical"], "description": "Operational impact level of the defect."},
                        "symptom": {"type": "string", "description": "Concrete, observable failure or unexpected behavior."},
                        "fingerprint": {"type": "string", "description": "Optional stable deduplication key; derived deterministically from component and symptom when omitted."},
                        "evidence": {"type": "string", "description": "Optional non-secret pointer to evidence (tool call id, file path, exit code, or session id)."},
                        "suggested_fix": {"type": "string", "description": "Optional concrete diagnosis or workaround hypothesis."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "resolve_friction",
                "Close friction records in `desk/_friction/` so the queue stays honest. Accepts the records' fingerprints, a status (`resolved` when it is fixed or no longer happens, `drained` when handed to tracked work), and a resolution naming the fix or linking the tracked work. An issue or queued message is not a worker's acceptance. Returns what it closed, any fingerprints it couldn't find, and the open backlog that remains; requires Friend or Family trust. Close records that share a root cause in one call; a record reported again later reopens on its own.",
                json!({
                    "type": "object",
                    "required": ["fingerprints", "status", "resolution"],
                    "properties": {
                        "fingerprints": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "Fingerprints of the records to close (the file names in `desk/_friction/` without `.json`)."},
                        "status": {"type": "string", "enum": ["resolved", "drained"], "description": "`resolved`: fixed, or it no longer happens. `drained`: handed to tracked work."},
                        "resolution": {"type": "string", "description": "The fix (commit, pull request, release or change), or the link to the issue, pull request or task that tracks it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "send_message",
                "Send text, files or a reaction through any machine's sense. Check unconfirmed text in `peek_session`; never resend iMessage. A2A acceptance is not completion; keep `message_id` for `sent_message_status`.",
                json!({
                    "type": "object",
                    "required": [AS_SAID, "sense", "conversation_id"],
                    "properties": {
                        AS_SAID: {"type": "string", "description": "One line: how this fits what people here have said about it and want now. Asked how everything is, the whole list first."},
                        "sense": {"type": "string", "description": "Such as `teams`, `imessage`, `mail`, `a2a` or `ahp`."},
                        "conversation_id": {"type": "string", "description": format!("The chat, or a session id (`<sense>:<conversation_id>`). For a2a, the peer's did:key; an agent in Family also gets your board.{}", self.peer_billing())},
                        "in_reply_to": {"type": "string", "description": "For a message headed `[message <id>, replying to ...]`, that first id. Any other was in the main chat: leave this out, or it starts a thread. When two wait on you, answer each in its own."},
                        "text": {"type": "string", "description": "Message/caption; optional with files/react. Before saying ready, reread the ask and open the result as they will; fix or report differences."},
                        "react": {"type": "string", "description": "Tapback (heart, thumbs_up, laugh). No text needed; not your final reply. Check `reacted`."},
                        "react_to": {"type": "string", "description": "With `react`: this chat's message id; separate from `in_reply_to`."},
                        "attachments": {
                            "type": "array",
                            "description": "Up to 25 MiB each (Family trust), and much less over A2A. On iMessage a file can leave minutes late, and its text waits with it: send words that can't wait first, on their own.",
                            "items": {
                                "type": "object",
                                "required": [AS_SEEN, "path"],
                                "properties": {
                                    AS_SEEN: {"type": "string", "description": "Open as they will. What stands out from other files/text, and what they'd ask: answer in `text` (or say you don't know), or fix the file. If nothing, \"none\"; if unopened, what you checked instead."},
                                    "path": {"type": "string"},
                                    "name": {"type": "string"},
                                    "mime": {"type": "string", "description": "If its bytes don't show it."}
                                }
                            }
                        }
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Friend)
            .needing_with("/attachments/0", Trust::Family)
            .in_chat(),
            ToolDescriptor::new(
                "sent_message_status",
                "Ask the receiving agent about one A2A message you sent from this chat. Read its waiting, running, completed or abandoned state, attempt count, and milliseconds since the receiver took it, not time to completion. The lookup sends no message and starts no turn. A relay acceptance or an unavailable answer doesn't tell you what the receiver did.",
                json!({
                    "type": "object",
                    "required": ["message_id"],
                    "properties": {
                        "message_id": {"type": "string", "description": "Copy this from the `send_message` A2A receipt."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "voice_call",
                "Phone someone in your voice, from your own number. They hear `opening` after their hello. If your voice holds the call, `outcome` is `asks` (a `question`: answer at once with `call_id` and `answer`), `over` (all both sides said) or `on` (a message came for you; `call_id` alone returns to the call). Otherwise it says if they picked up (voicemail counts); the call is its own session. Another of your machines may phone (`via`). Somebody with a chat is rung from it; from elsewhere your reason goes there (`handed`). In a chat, ring only its person; `hand_off` the rest. Family, or a call put here.",
                json!({
                    "type": "object",
                    "properties": {
                        "to": {"type": "string", "description": "To call someone (with `opening`): the number, in E.164 form, for example `+15551234567`."},
                        "for": {"type": "string", "description": "Who it's for, by name or friend id, when several people have the number."},
                        "opening": {"type": "string", "description": "Your first words, exactly as they'll hear them: `Hi, I'm [name]'s digital assistant.`, with the name of the person you work for, then what you'd like, in one or two short sentences. Anybody may pick up, so if any of it is private, ask for the person and don't say what it's about. Whoever picks up hangs up on silence, so it's said for you, with no turn first."},
                        "purpose": {"type": "string", "description": "Why you're calling: what to find out or settle, every fact they may ask for, and what may be agreed to without asking you. Your voice knows nothing else about it. Below Family, a call put here keeps its own."},
                        "call_id": {"type": "string", "description": "Instead of `to`: the call to answer a question on, or to stay with."},
                        "answer": {"type": "string", "description": "With `call_id`: what you'd have the voice tell them, in a sentence. It answers the question it asked you. If it asked none, it still hears this at once and acts on it, for example `Wrong number: apologise and hang up`."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat()
            .checking_trust()
            .needing(Trust::Family),
            family_request::descriptor(),
            ToolDescriptor::new(
                "steer_session",
                "Tap another of your sessions on the shoulder with guidance (\"I told Pat you'd send the deck\"). A running turn makes the calls it has decided on, then reads it before its next step, unless you set `said_by` or `urgent`; an idle session, at the start of its next turn. Check the returned `id` in `peek_session`: `steer_undelivered` means the model refused the turn before it read the note, so the note won't run later. Nobody in its chat sees it. Family trust.",
                json!({
                    "type": "object",
                    "required": ["session", "guidance"],
                    "properties": {
                        "session": {"type": "string", "description": "The session to steer, by its name or its id on the now board (`imessage chat with Pat` or `imessage:any;+;421f…`). A name several share means the one newest on your board; the result lists the rest in `same_name`. A whole id is quickest: a whole piece of one between its colons (`stock` for `scheduled:stock`, but not `sto`) asks your other machines first, which takes 10 to 20 seconds, and works only when it fits one session."},
                        "guidance": {"type": "string", "description": "What it should know or do. Give a person's exact words and what they were about; mark any idea of your own as yours."},
                        "said_by": {"type": "string", "description": "Whose words these are, when you're passing on what a person said. They count as if that person wrote there: the running turn reads them before it acts again."},
                        "urgent": {"type": "boolean", "description": "Set it when your own note can't wait for the calls that turn has already decided on, such as \"I already answered Sam, skip it\". The ones that act and haven't started are skipped, so leave it out for news."},
                        "on": {"type": "string", "description": "The machine whose session you mean, when several have one with this name. A chat is always steered where its sense is."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Family)
            .in_chat(),
            ToolDescriptor::new(
                "set_time_zone",
                "Set where someone is in time, so every session shows their local time and schedules in their time. Set it as soon as you can tell, from when they write, their locale or what they say (\"off to bed\", \"just landed in Tokyo\"); don't wait to be told. Your own judgement holds until they or their device say otherwise. Returns their local time now.",
                json!({
                    "type": "object",
                    "required": ["time_zone"],
                    "properties": {
                        "friend_id": {"type": "string", "description": "Whose zone; by default the person in this 1:1 chat."},
                        "time_zone": {"type": "string", "description": "IANA zone, like `America/Los_Angeles` or `Europe/London`."},
                        "source": {"type": "string", "enum": ["agent", "person", "sense"], "description": "`agent` (default): your judgement. `person`: they told you. `sense`: their device reported it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing_for("anyone but the person in this 1:1 chat", Trust::Family)
            .in_chat(),
            ToolDescriptor::new(
                "whereabouts",
                "Where someone is now, when they share their location with you in Find My. No need to ask them for a pin; it opens and quits Find My, here or on the one of your machines that can (`on`), in 10 seconds to a few minutes. Returns `place` as Find My words it, `status` (`Live`, or how old it is), `source` and `read_at`. When Find My can't say, it returns the last location they sent in a message, with its age and why the live one failed. `matched_by: name only` means Find My showed a name, not their number, so it could be a namesake. Family trust.",
                json!({
                    "type": "object",
                    "properties": {
                        "friend_id": {"type": "string", "description": "Whose place; by default the person in this 1:1 chat."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "mail_sender",
                "Let someone's mail reach you, or turn it away. Mail from an address nobody has decided on waits in the Screener, and you're told who wrote. `peek_session` on `mail:owner-private:mail-screener` shows who has written, decided on or not. Let them in and each message starts a turn, those still waiting included, however old, and the answer says how many; turn them away and nothing they send does. It takes effect at once, a later decision replaces it, and repeating one is safe. Decide when family asks, or when you know who it is. Family trust.",
                json!({
                    "type": "object",
                    "required": ["sender", "decision"],
                    "properties": {
                        "sender": {"type": "string", "description": "Their email address, like `sam@example.com`."},
                        "decision": {"type": "string", "enum": ["let_in", "turn_away"]},
                        "reason": {"type": "string", "description": "Who decided and why, in a sentence, kept with the decision."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .needing(Trust::Family)
            .in_chat(),
            ToolDescriptor::new(
                "vouch_for",
                "Keep a friend's word that somebody is with them, so that person can write to you in any group the friend is in too, as an acquaintance; their direct messages still start nothing. Use it when whoever you are answering says so themselves (\"Pip's with me\"), in the group or, on iMessage, in their own chat before it. Elsewhere it holds only in the group it is said in. What a stranger says about who they are is no reason, whoever passes it on. Somebody a friend added to an iMessage group needs none. Friend trust.",
                json!({
                    "type": "object",
                    "required": ["address"],
                    "properties": {
                        "address": {"type": "string", "description": "Their address, as the group's people show it, like `+15550100001`."},
                        "take_back": {"type": "boolean", "description": "true forgets it, when the friend says they aren't after all."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "open_folder",
                "Open one folder at the top of your bundle to one chat, so that turns there begun by someone below Family can read it, except what is in a `.git`; they can't change it. Without it they see only `skills`, the files sent in their chat and its temporary folder. Do it when family asks for something that chat needs (Nora wants a page for the shop chat: open `site`), after checking that nothing in it, old copies included, is about anyone else. It stays open until you `close` it, which also stops jobs guests left running there. With no arguments, lists what is open to whom. Family trust.",
                json!({
                    "type": "object",
                    "properties": {
                        "folder": {"type": "string", "description": "The folder's name, like `site`. It opens whole."},
                        "chat": {"type": "string", "description": "The chat, by its name or its id on the now board (`imessage group \"Shop\"`), whole; by default this one. A thread is a chat of its own."},
                        "close": {"type": "boolean", "description": "true closes it again."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
            ToolDescriptor::new(
                "peek_session",
                "Read sessions newest first, with running turns. `answered` is your terminal/MCP reply. To pass one on exactly, pipe `ouro-v2 sessions --message <id>`. Family trust.",
                json!({
                    "type": "object",
                    "properties": {
                        "session": {"type": "string", "description": "Its name, or its id on the now board. Leave it out to read them all together."},
                        "since": {"type": "string", "description": "From this UTC date-time or message id on."},
                        "until": {"type": "string", "description": "Before this one."},
                        "limit": {"type": "integer", "minimum": 1, "description": "Default 20, no maximum."},
                        "message": {"type": "string", "description": "Just this one, by its `id`. It also opens one a model refused (`refused`), whose words are left out everywhere else. That may get this turn refused too, and later turns here don't see the words unless you open it again."},
                        "on": {"type": "string", "description": "The machine, when several share the name."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            super::shared_login::descriptor(),
            super::chat_secrets::descriptor(),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let result = match call.name.as_str() {
            "record_feedback" => moments::record(
                &self.bundle_root,
                self.store.as_deref(),
                &self.redactor,
                self.clock.now_ms(),
                &call.input,
                ctx,
            ),
            "desk_record_write" => call.input["text"]
                .as_str()
                .ok_or_else(|| "`text` is required".to_string())
                .and_then(|text| {
                    let today = ouro_arc::day_from_ms(self.clock.now_ms());
                    self.note_down(ctx, DeskKind::Diary, &today, text)
                }),
            "friend_note_write" => {
                match (call.input["friend"].as_str(), call.input["text"].as_str()) {
                    (Some(friend), Some(text)) => {
                        let name = format!("friend-{friend}");
                        self.note_down(ctx, DeskKind::Notes, &name, &self.dated(text))
                    }
                    _ => Err("`friend` and `text` are required".into()),
                }
            }
            "desk_search" => ctx.needs_own("desk_search").and_then(|()| {
                let query = call.input["query"].as_str().ok_or("`query` is required")?;
                Ok(self.search(query).to_string())
            }),
            "arc_query" => self.arc_query(&call.input, ctx),
            "costs" => ctx.needs_own("costs").and_then(|()| {
                let store = self.store.as_ref().ok_or("nothing is counted here yet")?;
                let zone = jiff::tz::TimeZone::system();
                let costs = crate::costs::report(store, self.clock.now_ms(), &zone)?;
                Ok(self.redactor.redact(&costs.to_string()))
            }),
            "sense_status" => self.sense_status(ctx),
            "report_friction" => self.report_friction(&call.input, ctx),
            "resolve_friction" => self.resolve_friction(&call.input, ctx),
            "send_message" => self.send_message(&call.input, &call.id, ctx, cancel),
            "sent_message_status" => ctx.needs_friend("sent_message_status").and_then(|()| {
                self.sent_message_status(&call.input, ctx, cancel)
                    .map(|status| status.to_string())
                    .map_err(|e| e.to_string())
            }),
            "voice_call" => self.voice_call(&call.input, &call.id, ctx, cancel),
            "family_request" => self.family_request(&call.input, ctx),
            "steer_session" => self.steer_session(&call.input, &call.id, ctx, cancel),
            "open_folder" => self.open_folder(&call.input, ctx),
            "peek_session" => self.peek_session(&call.input, &call.id, ctx, cancel),
            "whereabouts" => self.whereabouts(call, ctx, cancel),
            "mail_sender" => self.mail_sender(&call.input, ctx),
            "vouch_for" => self.vouch_for(&call.input, ctx),
            "set_time_zone" => self.set_time_zone(&call.input, ctx),
            "shared_login" => super::shared_login::run(&self.bundle_root, &call.input, ctx, cancel),
            "keep_secret" => super::chat_secrets::run(
                &self.bundle_root,
                self.store.as_deref(),
                &self.redactor,
                self.host().as_ref(),
                &call.input,
                ctx,
                cancel,
            ),
            other => Err(format!(
                "unknown tool `{other}` in session {}",
                ctx.session_id
            )),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}

/// The bundle's pinned plugins.
const LOCKFILE: &str = "plugins.lock.json";

fn read_lockfile(bundle_root: &Path) -> Result<Vec<u8>, ErrorKind> {
    std::fs::read(bundle_root.join(LOCKFILE)).map_err(|e| e.kind())
}

/// Loaded Agent Plugins 1.0 + merged SkillRegistry (including embedded `skill-management` and
/// both Agent Plugins 1.0 and legacy v1 plain-markdown bundle skills).
pub struct BundleExtensions {
    pub plugins: Vec<Plugin>,
    pub skills: SkillRegistry,
    /// Blocking lockfile or pinned-plugin integrity errors (never set for legacy v1 markdown skills).
    pub plugin_diagnostics: Vec<String>,
    /// Non-blocking informational notes for legacy v1 bundle skills or skipped entries.
    pub skill_notes: Vec<String>,
    /// The plugins `agent.json` names that weren't on this machine when these were loaded, and
    /// the home folder they come to.
    pub(crate) absent: Vec<(PathBuf, String)>,
    /// `plugins.lock.json` as it was when these were loaded.
    lockfile: Result<Vec<u8>, ErrorKind>,
    /// The pins these were loaded by: the lockfile's, or the last good ones while it can't be read.
    pub(crate) pins: Lockfile,
    pub(crate) broken: Vec<Broken>,
}

/// A plugin that didn't load: how to try it again, and why it failed.
pub(crate) struct Broken {
    load: Box<dyn Fn() -> Result<Plugin, String> + Send + Sync>,
    why: String,
}

impl BundleExtensions {
    /// Loads a plugin. One that doesn't load is kept in `broken`, so that [`Self::outdated`]
    /// notices its repair.
    pub(crate) fn load_or_watch(
        broken: &mut Vec<Broken>,
        load: impl Fn() -> Result<Plugin, String> + Send + Sync + 'static,
    ) -> Result<Plugin, String> {
        load().inspect_err(|why| {
            broken.push(Broken {
                why: why.clone(),
                load: Box::new(load),
            });
        })
    }

    /// Whether to load these again: the lockfile changed, a plugin that didn't load now does or
    /// fails another way, or the folder of one that did is gone. Desk's own copy is left out,
    /// because its server gets that again.
    pub(crate) fn outdated(&self, bundle_root: &Path) -> bool {
        self.lockfile != read_lockfile(bundle_root)
            || (self.plugins.iter()).any(|p| p.name != "desk" && !p.root.is_dir())
            || (self.broken.iter()).any(|b| (b.load)().err().as_ref() != Some(&b.why))
    }

    /// What is wrong with the plugins now: those that didn't load, and those still missing.
    pub fn plugin_problems(&self) -> Vec<String> {
        self.plugin_problems_beside(&[])
    }

    /// [`Self::plugin_problems`], without the missing plugins that the running daemon `has`.
    pub(crate) fn plugin_problems_beside(&self, has: &[&str]) -> Vec<String> {
        let absent = self.absent.iter();
        let absent = absent.filter(|(_, name)| !has.contains(&name.as_str()));
        let absent = absent.map(|(home, name)| {
            crate::hands::desk::missing(home, name).unwrap_or_else(|| {
                format!("plugin `{name}` has arrived: its skills work from the next turn")
            })
        });
        self.plugin_diagnostics
            .iter()
            .cloned()
            .chain(absent)
            .collect()
    }

    /// The plugins and skills, as `sense_status` shows them to the agent and its owner.
    pub fn report(&self) -> Value {
        let plugins = self.plugins.iter().map(|p| {
            json!({
                "name": p.name,
                "version": p.version,
                "skills_count": p.skills.len(),
                "mcp_servers_count": p.mcp_servers.len(),
            })
        });
        json!({
            "plugins_count": self.plugins.len(),
            "plugins": plugins.collect::<Vec<_>>(),
            "plugin_diagnostics": self.plugin_problems(),
            "skills_count": self.skill_names().len(),
            "skill_notes": self.skill_notes,
        })
    }

    /// The bundle's plugins and skills, with the built-in Desk when the agent has it and the
    /// plugins `agent.json` names, or why one of those is missing. A lockfile that can't be read,
    /// perhaps because it is half saved, leaves the pinned plugins of `last` in use, even one whose
    /// folder has changed since, so a plugin that guards the agent with a hook isn't switched off.
    pub fn load(
        bundle_root: &Path,
        from_desk: Vec<Result<Plugin, String>>,
        last: Option<&Self>,
    ) -> Self {
        let mut plugins = Vec::new();
        let mut broken = Vec::new();
        let mut plugin_diagnostics = Vec::new();
        let mut skill_notes = Vec::new();
        let lockfile = read_lockfile(bundle_root);
        let plugins_dir = bundle_root.join("plugins");
        let pins = match &lockfile {
            Ok(bytes) => Lockfile::parse(bytes).map_err(|e| e.to_string()),
            Err(ErrorKind::NotFound) => Ok(Lockfile::default()),
            Err(e) => Err(format!("it can't be read: {e}")),
        };
        let (pins, kept) = pins.map(|pins| (pins, None)).unwrap_or_else(|why| {
            plugin_diagnostics.push(format!("{LOCKFILE}: {why}"));
            (last.map(|l| l.pins.clone()).unwrap_or_default(), last)
        });
        for name in pins.plugins.keys() {
            // The root tells a pinned plugin from one of Desk's with the same name.
            let root = plugins_dir.join(name).canonicalize().ok();
            let loaded = kept.and_then(|last| {
                (last.plugins.iter()).find(|p| p.name == *name && Some(&p.root) == root.as_ref())
            });
            if let Some(plugin) = loaded {
                plugins.push(plugin.clone());
                continue;
            }
            let (store, pins, name) = (PluginStore::new(&plugins_dir), pins.clone(), name.clone());
            let load = move || {
                load_pinned(&store, &pins, &name).map_err(|e| format!("plugin `{name}`: {e}"))
            };
            match Self::load_or_watch(&mut broken, load) {
                Ok(plugin) => plugins.push(plugin),
                Err(why) => plugin_diagnostics.push(why),
            }
        }
        let mut builder = SkillRegistry::builder().with_builtin();
        for p in &plugins {
            builder = builder.with_plugin(p);
        }
        let mut skills = match builder.build() {
            Ok(reg) => reg,
            Err(e) => {
                plugin_diagnostics.push(format!("plugin skills conflict: {e}"));
                SkillRegistry::builder()
                    .with_builtin()
                    .build()
                    .unwrap_or_default()
            }
        };
        // Load BOTH Agent Plugins 1.0 skills and legacy v1 plain-markdown skills from
        // `<bundle>/skills/` gracefully so one bad or legacy file never drops the rest.
        let bundle_skills_dir = bundle_root.join("skills");
        if bundle_skills_dir.is_dir() {
            let loaded = load_bundle_skills_lenient(&bundle_skills_dir);
            skill_notes.extend(loaded.notes);
            let merge_notes = skills.merge_bundle_skills(loaded.skills);
            skill_notes.extend(merge_notes);
        }
        for plugin in from_desk {
            match plugin {
                Ok(mut plugin) => {
                    // A skill the agent already has under the same name is the one it chose.
                    plugin.skills.retain(|s| skills.get(&s.name).is_none());
                    skills.merge_bundle_skills(plugin.skills.clone());
                    plugins.push(plugin);
                }
                Err(why) => plugin_diagnostics.push(why),
            }
        }
        Self {
            plugins,
            skills,
            plugin_diagnostics,
            skill_notes,
            absent: Vec::new(),
            lockfile,
            pins,
            broken,
        }
    }

    pub fn skill_names(&self) -> Vec<String> {
        self.skills.list().map(|s| s.name.clone()).collect()
    }

    pub fn skill_list(&self) -> Vec<&Skill> {
        self.skills.list().collect()
    }
}

/// Where a send goes: its non-empty `sense` and `conversation_id`, trimmed, and the message it
/// answers inline, if `in_reply_to` names one.
pub(crate) struct Destination<'a> {
    pub(crate) sense: &'a str,
    pub(crate) conversation_id: &'a str,
    pub(crate) in_reply_to: Option<&'a str>,
}

/// Whether `sense` conversation `conversation_id` is the chat the turn in `session`
/// (`transport:conversation`, maybe with `#thread`) answers. Unsure counts as elsewhere.
pub(crate) fn in_chat(session: &str, sense: &str, conversation_id: &str) -> bool {
    let chat = session.split('#').next().unwrap_or(session);
    chat.split_once(':')
        .is_some_and(|(transport, conversation)| {
            transport == sense && same_chat(conversation) == same_chat(conversation_id)
        })
}

/// The key every retry of call `call_id` of `tool` shares (see [`DaemonTools::call_key`]).
fn retry_key(tool: &str, session_id: &str, call_id: &str, content: &str) -> String {
    // The now board splits the key at its colons to find the session.
    let call_id = call_id.replace(':', "_");
    let digest = Sha256::digest(content.as_bytes());
    let short: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("tool:{tool}:{session_id}:{call_id}:{short}")
}

/// What a `send_message` sends besides its files, as its idempotency key digests it.
fn sent_content(to: &Destination<'_>, text: &str) -> String {
    let reply = to
        .in_reply_to
        .map(|id| format!("\0in_reply_to\0{id}"))
        .unwrap_or_default();
    format!("{}\0{}\0{text}{reply}", to.sense, to.conversation_id)
}

/// A file of a message, as the same key digests it.
fn sent_file(sha256: &str, name: &str) -> String {
    format!("\0{sha256}\0{name}")
}

/// What a message says with its `files`, as the journal keeps those: by what they hold, since
/// another one may have the same name.
pub(crate) fn sent_whole(text: &str, files: &[Value]) -> String {
    files.iter().fold(sent_text(text, &[]), |said, file| {
        let word = |name: &str| file[name].as_str().unwrap_or_default();
        said + &sent_file(word("handle"), word("name"))
    })
}

/// Where a message held for what another copy sent is noted, before its words: the chat, and the
/// files it has, which `said` ([`sent_whole`]) has after its `text`.
fn held_at(to: &Destination<'_>, text: &str, said: &str) -> String {
    let files = said.strip_prefix(text.trim()).unwrap_or_default();
    format!("copy\0{}{files}\0\0", sent_content(to, ""))
}

/// Whether `call` is this message, held before: in the same words, or with some added, such as that
/// it may be a repeat.
fn held_as(
    (from, held): &(String, String),
    session: &str,
    to: &Destination<'_>,
    text: &str,
    said: &str,
) -> bool {
    let words = held.strip_prefix(&held_at(to, text, said));
    from == session && words.is_some_and(|words| text.contains(words))
}

/// Whether this machine's iMessage sense can look in Find My.
pub(crate) fn finds_people(host: &Host) -> bool {
    let locate = ActionName::PersonLocate.as_str();
    let withheld = |h: &HealthReport| h.cannot.iter().any(|a| a == locate);
    host.offers(IMESSAGE_SENSE, ActionName::PersonLocate)
        && !host.health(IMESSAGE_SENSE).as_ref().is_some_and(withheld)
}

/// Whether this machine can phone someone now.
pub(crate) fn phones(host: &Host) -> bool {
    host.offers(VOICE_SENSE, ActionName::VoicePlaceCall)
}

/// A phone call the voice holds by itself: its id or, until the voice has told it, the key it was
/// asked for under.
enum Phoned {
    Call(String),
    Key(String),
}

impl Phoned {
    /// `why`, with which call it is about.
    fn named(&self, why: &str) -> String {
        match self {
            Self::Call(id) => format!("{why} (`call_id` {id})"),
            Self::Key(_) => why.into(),
        }
    }
}

fn lock_questions(
    of: &Mutex<HashMap<String, Option<String>>>,
) -> std::sync::MutexGuard<'_, HashMap<String, Option<String>>> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a call the voice doesn't hold came to, for the agent that made it.
fn became_of(outcome: &str, id: &str) -> String {
    match outcome {
        "answered" => format!("they (or their voicemail) picked up; the call is its own session (`voice_pstn:{id}`), which starts once they've answered your opening, or kept quiet for a few seconds after it"),
        "ringing" => "still ringing when the wait ran out, so don't call again: if they pick up, the call starts its own session".into(),
        "hung-up" => "they picked up but hung up before anything was said".into(),
        _ => "they didn't pick up; nothing was said".into(),
    }
}

/// The voice's result for `request`, for as long as the connection that brings it is there and
/// nobody says `enough`.
fn wait_while_connected(
    host: &Host,
    request: &str,
    enough: impl Fn() -> bool,
) -> Option<ActionResult> {
    let began = Instant::now();
    loop {
        // Asked first: a result that came before the connection went is still there.
        let last = !host.may_answer(request) || enough() || began.elapsed() > VOICE_CALL_WAIT;
        let look = if last { Duration::ZERO } else { PHONE_LOOK };
        match host.wait_action_result(request, look) {
            None if !last => {}
            done => return done,
        }
    }
}

/// What the `voice_call` with `input` does, as its key and its journal digest it.
pub(crate) fn phoned_by(input: &Value) -> String {
    let word = |name: &str| input[name].as_str().unwrap_or_default().trim();
    format!("{}\0{}", word("to"), word("purpose"))
}

/// The key a `voice_call` made for another machine is journaled under.
pub(crate) fn phone_key(session_id: &str, call_id: &str, input: &Value) -> String {
    retry_key("voice_call", session_id, call_id.trim(), &phoned_by(input))
}

/// The key `send_message` call `call_id` sends under, its files being those `input` names by what
/// they hold. `None` when `input` names no destination.
pub(crate) fn sent_key(session_id: &str, call_id: &str, input: &Value) -> Option<String> {
    if let Some(tap) = tapback(input).ok()? {
        let files = input["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| Some((f["sha256"].as_str()?, f["name"].as_str()?)))
            .collect::<Option<Vec<_>>>()?;
        let text = input["text"].as_str().unwrap_or_default();
        let content = tap.request(&destination(input).ok()?, text, &files);
        let tool = if ouro_core::waiting::sends_message(input) {
            "send_message"
        } else {
            "react"
        };
        return Some(retry_key(tool, session_id, call_id.trim(), &content) + Tapback::KEY_SUFFIX);
    }
    let mut content = sent_content(
        &destination(input).ok()?,
        input["text"].as_str().unwrap_or_default(),
    );
    for file in input["attachments"].as_array().into_iter().flatten() {
        if let (Some(sha256), Some(name)) = (file["sha256"].as_str(), file["name"].as_str()) {
            content.push_str(&sent_file(sha256, name));
        }
    }
    Some(retry_key(
        "send_message",
        session_id,
        call_id.trim(),
        &content,
    ))
}

/// The step is assigned before its calls run. Model call ids alone can recur even in
/// the same turn, and a path in the saved input doesn't identify the uploaded bytes.
pub(crate) fn send_binding(
    session: &str,
    turn: &str,
    step: &str,
    id: &str,
    input: &Value,
) -> String {
    let identity = ouro_sense_sdk::canonical_json(&json!([session, turn, step, id, input]));
    format!("{:x}", Sha256::digest(identity.as_bytes()))
}

fn bind_send_call(
    store: &ArcStore,
    session: &str,
    id: &str,
    input: &Value,
    key: &str,
    prefix: &str,
) -> ouro_arc::Result<Option<String>> {
    let Some(saved) = store.session_history_blob(session)? else {
        // Direct tool calls outside a turn have no saved step to resume.
        return Ok(None);
    };
    let history: Vec<Message> = serde_json::from_str(&saved)?;
    let Some(last) = history.iter().rev().find(|m| !m.proactive_outbound) else {
        return Ok(None);
    };
    let (Some(turn), Some(step)) = (
        history.iter().rev().find_map(crate::resume::turn_key),
        last.id.as_deref(),
    ) else {
        return Ok(None);
    };
    let calls = last.tool_uses();
    if !calls.contains(&(id, "send_message", input)) {
        return Ok(None);
    }
    if calls.iter().filter(|c| c.0 == id).count() != 1 {
        return Err(ouro_arc::ArcError::Invalid {
            what: "send_message",
            detail: "two calls have the same ID in this step".into(),
        });
    }
    let binding = send_binding(session, turn, step, id, input);
    store.bind_send(&format!("{prefix}{binding}"), key)?;
    Ok(Some(turn.into()))
}

/// The result of a call that went out before the turn was cut off. A saved iMessage
/// step must have its own binding; never guess by re-reading the original file.
pub(crate) fn sent_receipt(
    store: &ArcStore,
    session_id: &str,
    turn: &str,
    step: Option<&str>,
    call_id: &str,
    input: &Value,
) -> ouro_arc::Result<Option<String>> {
    let Ok(to) = destination(input) else {
        return Ok(None);
    };
    let binding = step.map(|step| send_binding(session_id, turn, step, call_id, input));
    let Ok(tap) = tapback(input) else {
        return Ok(None);
    };
    let Some(tap) = tap else {
        let key = sent_key(session_id, call_id, input);
        return Ok(
            text_receipt(store, input, &to, binding.as_deref(), key.as_deref())?
                .map(|r| r.to_string()),
        );
    };
    let Some(binding) = binding else {
        return Ok(None);
    };
    let Some(key) = store.bound_send(&format!("{TAPBACK_BINDING}{binding}"))? else {
        return Ok(None);
    };
    // The sender keeps the other copy's whole result, including a handoff or partial success.
    if let Some(row) = store.get_side_effect(&key)?
        && row.action == ouro_arc::SENT_ELSEWHERE
        && let Some(mut receipt) = row.receipt
    {
        receipt["replayed"] = json!(true);
        return Ok(tap.recovered(input, &receipt.to_string()).ok());
    }
    let tried = tap.tried(store, &dispatch_id(session_id, &key))?;
    let mut receipt = if ouro_core::waiting::sends_message(input) {
        if let Some(text) = text_receipt(store, input, &to, Some(&binding), Some(&key))? {
            text
        } else {
            // A busy chat journals the handoff as an inbound, not a text delivery.
            if !text_was_handed(store, session_id, &key, &to)? {
                if tried.is_some() {
                    let mut receipt = unconfirmed_text(&to);
                    tap.replay(&mut receipt, tried);
                    return Ok(Some(receipt.to_string()));
                }
                return Ok(None);
            }
            handed_over(to.sense, to.conversation_id, ALREADY_HANDED)
        }
    } else if matches!(tried, Some(Tried::On | Tried::Refused)) {
        json!({"sense": to.sense, "conversation_id": to.conversation_id})
    } else {
        return Ok(None);
    };
    tap.replay(&mut receipt, tried);
    Ok(Some(receipt.to_string()))
}

pub(crate) fn text_was_handed(
    store: &ArcStore,
    from: &str,
    key: &str,
    to: &Destination<'_>,
) -> ouro_arc::Result<bool> {
    let handed = Handed {
        from,
        text: "",
        in_reply_to: to.in_reply_to,
        key,
    };
    let sql = "SELECT 'true' FROM inbound_journal
               WHERE (idempotency_key = ?1 || ':' || transport || ':' || ?2
                   OR idempotency_key = ?1 || ':' || transport || ':' || ?5)
               AND json_extract(payload,'$.params.conversation_id') = ?3
               AND json_extract(payload,'$.params.transport_meta.relay.from') = ?4";
    Ok(store
        .find_payload(
            sql,
            &[
                to.sense,
                &handed.journal_key(),
                to.conversation_id,
                from,
                key,
            ],
        )?
        .is_some())
}

pub(crate) fn unconfirmed_text(to: &Destination<'_>) -> Value {
    json!({
        "sense":to.sense,"conversation_id":to.conversation_id,"delivered":false,
        "text_error":"Text outcome unconfirmed. Check the chat before sending again."
    })
}

fn failed_text(
    store: &ArcStore,
    row: &ouro_arc::SideEffectRecord,
    to: &Destination<'_>,
) -> ouro_arc::Result<Option<Value>> {
    match row.status {
        ouro_arc::SideEffectStatus::Unknown => Ok(Some(unconfirmed_text(to))),
        ouro_arc::SideEffectStatus::Cleared
            if store.flag(&format!("refused:{}", row.idempotency_key))? =>
        {
            Ok(Some(json!({
                "sense":to.sense,"conversation_id":to.conversation_id,"delivered":false,
                "text_error":"Text send was refused; nothing was sent. Check the chat before sending again.",
                "text_refused":true
            })))
        }
        _ => Ok(None),
    }
}

pub(crate) fn text_receipt(
    store: &ArcStore,
    input: &Value,
    to: &Destination<'_>,
    binding: Option<&str>,
    key: Option<&str>,
) -> ouro_arc::Result<Option<Value>> {
    // A session-prefixed target is valid tool input, but the sense bridge compares
    // actual chat IDs to decide whether another final reply is needed.
    let delivered = |receipt: Value| {
        if to.sense == IMESSAGE_SENSE || matches!(tapback(input), Ok(Some(_))) {
            let target = json!({"sense":to.sense,"conversation_id":to.conversation_id});
            said_receipt(&target, &receipt)
        } else {
            said_receipt(input, &receipt)
        }
    };
    if let Some(binding) = binding
        && to.sense == IMESSAGE_SENSE
    {
        let Some(key) = store.bound_send(binding)? else {
            return Ok(None);
        };
        let (Some(record), Some(sent)) = store.get_side_effect_and_payload(&key)? else {
            return Ok(None);
        };
        let address = (IMESSAGE_SENSE.into(), to.conversation_id.into());
        if matches!(tapback(input), Ok(Some(_)))
            && is_same_message(&record, &sent.payload, to, &address, input)
            && let Some(failed) = failed_text(store, &record, to)?
        {
            return Ok(Some(failed));
        }
        if record.status != ouro_arc::SideEffectStatus::Receipt
            || !is_same_message(&record, &sent.payload, to, &address, input)
            || record
                .receipt
                .as_ref()
                .and_then(|r| r["external_message_id"].as_str())
                .is_none_or(|id| id.trim().is_empty() || id.starts_with("ouro:"))
        {
            return Ok(None);
        }
        return Ok(record.receipt.map(delivered));
    }
    let Some(key) = key else {
        return Ok(None);
    };
    let (row, payload) = store.get_side_effect_and_payload(key)?;
    if to.sense == receipts::PEERS
        && matches!(tapback(input), Ok(Some(_)))
        && let Some(row) = &row
        && row.status == ouro_arc::SideEffectStatus::Attempted
        && row.receipt.is_none()
        && let Some(payload) = &payload
        && key_is_of(key, input) == Some(true)
        && is_same_message(
            row,
            &payload.payload,
            to,
            &(
                to.sense.into(),
                payload.payload["conversation_id"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
            ),
            input,
        )
        && let Some(wait) = store.peer_wait(&row.digest)?
        && wait.key == key
        && wait.attempt == row.attempts
        && wait.machine == store.machine()
    {
        return Ok(Some(queued_receipt(wait.until_ms)));
    }
    if matches!(tapback(input), Ok(Some(_)))
        && let (Some(row), Some(payload)) = (&row, &payload)
        && (binding.is_some() || key_is_of(key, input) == Some(true))
        && is_same_message(
            row,
            &payload.payload,
            to,
            &(
                to.sense.into(),
                payload.payload["conversation_id"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
            ),
            input,
        )
        && let Some(failed) = failed_text(store, row, to)?
    {
        return Ok(Some(failed));
    }
    Ok(row.and_then(|row| {
        let receipt = row.receipt?;
        // Another copy's says whether it delivered the message or handed it to a turn.
        Some(match row.action == ouro_arc::SENT_ELSEWHERE {
            true => replayed_elsewhere(receipt),
            false => delivered(receipt),
        })
    }))
}

/// The receipt another copy gave, as said when it is found again.
pub(crate) fn replayed_elsewhere(mut receipt: Value) -> Value {
    if let Some(fields) = receipt.as_object_mut() {
        fields.remove("via_machine");
    }
    report_a2a_submission(&mut receipt);
    if receipt["delivered"] == true || receipt["submission"].is_string() {
        receipt["replayed"] = json!(true);
    }
    receipt
}

/// Whether `key` was made for the message `input` sends. `None` when a caller chose the key, so
/// that it says nothing of the message.
pub(crate) fn key_is_of(key: &str, input: &Value) -> Option<bool> {
    let made = ["tool:send_message:", "tool:react:"];
    let made = made.iter().find_map(|tool| key.strip_prefix(tool))?;
    let (_, content) = made.rsplit_once(':')?;
    // The parts are joined by NULs, so one inside a part could pass for another message.
    let parts = ["sense", "conversation_id", "in_reply_to", "text"];
    if parts
        .iter()
        .any(|part| input[part].as_str().is_some_and(|v| v.contains('\0')))
    {
        return None;
    }
    let own = sent_key("", "", input)?;
    Some(own.rsplit(':').next() == Some(content))
}

/// Whether `record`, which journaled `payload`, is of the message `input` sends `to` a
/// destination whose transport and chat are `address` now. Its files are the caller's to compare.
pub(crate) fn is_same_message(
    record: &ouro_arc::SideEffectRecord,
    payload: &Value,
    to: &Destination<'_>,
    address: &(String, String),
    input: &Value,
) -> bool {
    let digest = Sha256::digest(ouro_sense_sdk::canonical_json(payload).as_bytes());
    // The Control API sends to the id as it is given, prefix and all.
    let given = input["conversation_id"].as_str().unwrap_or_default();
    record.action == ouro_sense_sdk::method::OUTBOUND
        && record.digest == format!("{digest:x}")
        && payload["idempotency_key"] == record.idempotency_key
        && payload["transport"] == address.0
        && payload.get("thread_id").is_none_or(Value::is_null)
        && payload.get("composed_ui").is_none_or(Value::is_null)
        && [to.conversation_id, &address.1, given]
            .iter()
            .any(|chat| payload["conversation_id"] == *chat)
        && says_the_same(payload, to, input)
}

/// Whether the message journaled as `payload` has the words of `input` and answers the same one.
pub(crate) fn says_the_same(payload: &Value, to: &Destination<'_>, input: &Value) -> bool {
    let text = input["text"].as_str().unwrap_or_default();
    let went = payload["text"].as_str().unwrap_or_default();
    // A message to another agent went with what its turn had run (see `receipts::with`).
    let marked = to.sense == receipts::PEERS && went.contains(receipts::RAN_MARK);
    let written = |text: &str| {
        let words = text.split(receipts::RAN_MARK).next();
        words.unwrap_or_default().trim_end().to_string()
    };
    payload["in_reply_to"] == json!(to.in_reply_to)
        && (went == text || marked && written(went) == written(text))
}

pub(crate) fn text_only(sense: &str, id: &str) -> bool {
    sense.trim() == receipts::PEERS && id.starts_with(ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX)
}

fn report_text_only(receipt: &mut Value) -> bool {
    if !text_only(
        receipt["sense"].as_str().unwrap_or_default(),
        receipt["message_id"].as_str().unwrap_or_default(),
    ) {
        return false;
    }
    receipt["attachments"] = json!([]);
    receipt["attachment_error"] = json!(
        "Only the text was sent. The peer didn't accept the files. Don't repeat the text. Update the receiving agent before sending the files alone."
    );
    true
}

/// What a `send_message` with `input` says when it went out before, with `receipt`.
pub(crate) fn said_receipt(input: &Value, receipt: &Value) -> Value {
    // Another machine gave it to a turn there to say, so it may not have been sent.
    if receipt["handed"] == true {
        let to = |key: &str| input[key].as_str().unwrap_or_default();
        return handed_over(to("sense"), to("conversation_id"), ALREADY_HANDED);
    }
    let mut result = json!({
        "delivered": true,
        "sense": input["sense"],
        "conversation_id": input["conversation_id"],
        "message_id": receipt["external_message_id"],
        "delivered_at": receipt["delivered_at"],
        "replayed": true,
    });
    if is_unconfirmed(receipt) {
        say_unconfirmed(&mut result);
    }
    report_text_only(&mut result);
    report_a2a_submission(&mut result);
    result
}

pub(crate) fn destination(input: &Value) -> Result<Destination<'_>, String> {
    let sense = input["sense"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "`sense` (non-empty string) is required".to_string())?;
    let conversation_id = input["conversation_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "`conversation_id` (non-empty string) is required".to_string())?;
    // A session is named `<sense>:<conversation_id>` wherever an agent sees it (peek_session,
    // the now board, a friend's handle), so a session id passed here means its conversation.
    // No sense's own conversation ids start with its name, so the prefix is never theirs.
    let conversation_id = conversation_id
        .strip_prefix(sense)
        .and_then(|rest| rest.strip_prefix(':'))
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(conversation_id);
    let in_reply_to = match &input["in_reply_to"] {
        Value::Null => None,
        // Some models fill every field, so a blank one names no message.
        Value::String(id) => Some(id.trim()).filter(|id| !id.is_empty()),
        _ => {
            return Err(
                "`in_reply_to` must be a message id from that conversation (`message_id` in \
                 `<turn_context>`, or one in a `[message ...]` line); leave it out to send to \
                 the main chat"
                    .into(),
            );
        }
    };
    Ok(Destination {
        sense,
        conversation_id,
        in_reply_to,
    })
}

/// The files a `send_message` call attaches: `[{path, name?, mime?}]`, or bare path strings.
fn outbound_files(value: &Value) -> Result<Vec<OutboundFile>, String> {
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => {
            return Err(
                "`attachments` must be a list of files, like [{\"as_seen\": \"One face is cut off: why?\", \"path\": \"/full/path/photo.jpg\"}]"
                    .into(),
            );
        }
    };
    let optional = |item: &Value, key: &str| -> Result<Option<String>, String> {
        match &item[key] {
            Value::Null => Ok(None),
            Value::String(s) if s.trim().is_empty() => Ok(None),
            Value::String(s) => Ok(Some(s.trim().to_string())),
            _ => Err(format!("attachment `{key}` must be a string")),
        }
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let path = match item {
                Value::String(path) => Some(path.trim().to_string()),
                Value::Object(_) => optional(item, "path")?,
                _ => None,
            }
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                format!(
                    "attachment {} needs a `path` (absolute path string)",
                    idx + 1
                )
            })?;
            Ok(OutboundFile {
                path,
                name: optional(item, "name")?,
                mime: optional(item, "mime")?,
            })
        })
        .collect()
}

pub struct BaseToolsSpec<'a> {
    pub bundle_root: &'a Path,
    pub desk_home: Option<DeskHome>,
    pub workspace_root: &'a Path,
    pub store: Arc<ArcStore>,
    pub sandbox: Arc<Sandbox>,
    pub clock: Arc<dyn Clock>,
    pub redactor: Arc<SecretRedactor>,
    pub on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    pub sense_host: Arc<Mutex<Option<Host>>>,
    pub skills: Arc<SkillRegistry>,
    pub mcp_tools: Arc<McpClientTools>,
    pub event_relay: Option<crate::senses::events::Relay>,
    /// The agent's own model, which reads what a memory search finds and picks what matters.
    pub reader: Option<Arc<crate::hands::memory_reader::MemoryReader>>,
    pub runtime_info: RuntimeIntrospection,
    /// The daemon's per-session turn locks, so `send_message` records sends without racing turns.
    pub session_locks: SessionLocks,
    /// The turns running now, so `steer_session` can reach one; `None` where nothing runs.
    pub steering: Option<Arc<Steering>>,
    /// The agent's other machines, for a sense that isn't connected here.
    pub copies: CopiesSlot,
    /// Whose Messages `read_chat` reads here; `None` leaves the tool out.
    pub messages_home: Option<PathBuf>,
    /// Whether this process runs the scheduler, so a session can be woken from here.
    pub wakes: Arc<std::sync::atomic::AtomicBool>,
    pub extra: Vec<Arc<dyn ToolExecutor>>,
    /// Which turns' commands run apart from the daemon.
    pub apart: Option<ouro_hands::ApartFor>,
}

struct DaemonSearchKeyProvider {
    credentials: Option<Arc<CredentialManager>>,
    redactor: Arc<SecretRedactor>,
}

/// Reads search keys where `ouro-v2 auth --provider <tavily|brave-search>` stores them (the
/// agent's provider credential store), then the matching environment variable.
impl SearchKeyProvider for DaemonSearchKeyProvider {
    fn get_key(&self, name: &str) -> Option<String> {
        let provider = match name {
            ENV_BRAVE_SEARCH_API_KEY => "brave-search",
            ENV_TAVILY_API_KEY => "tavily",
            _ => return None,
        };
        let secret = match &self.credentials {
            Some(creds) => {
                let lookup = CredentialLookup {
                    allow_env_fallback: true,
                    ..CredentialLookup::default()
                };
                creds
                    .resolve(provider, &lookup)
                    .ok()?
                    .secret
                    .trim()
                    .to_string()
            }
            None => std::env::var(name).ok()?.trim().to_string(),
        };
        if secret.is_empty() {
            return None;
        }
        self.redactor.add_vault_value(&secret);
        Some(secret)
    }
}

/// The names a Copilot credential is stored under, the first one found being used, and the second
/// sign-in's.
const COPILOT_CREDENTIALS: [&str; 3] = ["github-copilot", "copilot", SECOND_COPILOT];

type CopilotSearch = SignedIn<std::result::Result<CopilotProvider, ModelError>>;

/// Runs `web_search` through GitHub Copilot's hosted search with the agent's own
/// `github-copilot` sign-ins, the same ones its lanes use. Built on first use and kept until
/// a new credential is stored, so a token exchange is cached like a lane's.
struct DaemonCopilotSearch {
    credentials: Arc<CredentialManager>,
    clock: Arc<dyn Clock>,
    ledger: Arc<dyn ouro_core::exec::ModelCallLog>,
    /// With [`CredentialManager::times_forgotten`] as it was before the credential was read.
    provider: Mutex<Option<([u64; 3], Arc<CopilotSearch>)>>,
}

impl DaemonCopilotSearch {
    fn provider(&self) -> std::result::Result<Arc<CopilotSearch>, String> {
        let mut built = self.provider.lock().unwrap_or_else(PoisonError::into_inner);
        let forgotten = COPILOT_CREDENTIALS.map(|name| self.credentials.times_forgotten(name));
        if let Some((_, provider)) = built.as_ref().filter(|(at, _)| *at == forgotten) {
            return Ok(Arc::clone(provider));
        }
        let ctx = BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
            clock: Arc::clone(&self.clock),
            sink: Arc::new(NullSink),
        };
        let make = |name| {
            let (transport, clock) = (Arc::clone(&ctx.transport), Arc::clone(&ctx.clock));
            let lookup = CredentialLookup::default();
            SignedIn::new(name, &self.credentials, &lookup, &ctx, move |settings| {
                let ProviderSettings::Copilot(config) = settings else {
                    return Err(ModelError::Invalid("not a Copilot credential".into()));
                };
                Ok(CopilotProvider::new(
                    config,
                    transport.clone(),
                    clock.clone(),
                ))
            })
        };
        let stored = |name: &&str| self.credentials.status(name, false).configured;
        let name = COPILOT_CREDENTIALS.iter().find(|name| stored(name));
        let provider = make(name.unwrap_or(&"github-copilot")).map_err(|error| match error {
            DaemonError::InvalidCredential { detail, .. } => {
                format!("the github-copilot credential is unusable: {detail}")
            }
            _ => "no github-copilot credential".into(),
        })?;
        let provider = Arc::new(provider);
        *built = Some((forgotten, Arc::clone(&provider)));
        Ok(provider)
    }
}

impl HostedSearch for DaemonCopilotSearch {
    fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> std::result::Result<Vec<SearchHit>, String> {
        let cancel = crate::costs::counted(&CancelToken::new(), Some(&self.ledger));
        let hits = self
            .provider()?
            .ask_named(|account, copilot| {
                copilot.as_ref().map_err(Clone::clone)?.web_search_in_turn(
                    query,
                    max_results,
                    &cancel,
                    account,
                )
            })
            .map_err(|e| e.to_string())?;
        Ok(hits
            .into_iter()
            .map(|h| SearchHit {
                title: h.title,
                url: h.url,
                snippet: h.snippet,
            })
            .collect())
    }
}

/// Builds the full base toolset for a bundle workspace: durable memory + FTS5 BM25 recall +
/// read-only SQLite introspection + runtime status + friction reporting + progressive-disclosure
/// skills + fs + multi-file patch + shell with persistent `ouro-arc` background
/// jobs + web reader + web search + configured MCP client tools + any caller-supplied extra
/// executors.
pub fn build_base_tools(spec: BaseToolsSpec<'_>) -> (Arc<dyn ToolExecutor>, Arc<JobManager>) {
    build_base_tools_with_credentials(spec, None)
}

/// Like [`build_base_tools`], additionally wiring vault-backed search API key resolution via
/// `credentials` for `web_search` keys (falling back to env vars when absent).
pub fn build_base_tools_with_credentials(
    spec: BaseToolsSpec<'_>,
    credentials: Option<Arc<CredentialManager>>,
) -> (Arc<dyn ToolExecutor>, Arc<JobManager>) {
    let jobs_dir = spec.bundle_root.join("state").join("jobs");
    let overflow_dir = spec.bundle_root.join("state").join("overflow");
    let jobs = Arc::new(JobManager::new(
        Arc::clone(&spec.store),
        Arc::clone(&spec.sandbox),
        jobs_dir,
    ));
    let habit_runner = spec.runtime_info.habit_runner.clone();
    let agent_name = spec.runtime_info.agent_name.clone();
    let mut daemon_tools =
        DaemonTools::new(spec.bundle_root.to_path_buf(), Arc::clone(&spec.clock))
            .with_redactor(Arc::clone(&spec.redactor))
            .with_store(Arc::clone(&spec.store))
            .with_sense_host(Arc::clone(&spec.sense_host))
            .with_session_locks(spec.session_locks)
            .with_steering(spec.steering.clone())
            .with_jobs(Arc::clone(&jobs))
            .with_copies(Arc::clone(&spec.copies))
            .with_mcp_tools(Arc::clone(&spec.mcp_tools))
            .with_runtime_info(spec.runtime_info);
    let mut schedule_tools = ScheduleTools::new(Arc::clone(&spec.store), Arc::clone(&spec.clock))
        .with_sense_host(spec.sense_host)
        .with_jobs(Arc::clone(&jobs))
        .with_redactor(Arc::clone(&spec.redactor))
        .with_runner_slot(habit_runner)
        .with_copies(Arc::clone(&spec.copies))
        .with_event_relay(spec.event_relay)
        .with_bundle_root(spec.bundle_root.to_path_buf());
    if let Some(hook) = spec.on_arc_write {
        daemon_tools = daemon_tools.with_arc_write_hook(Arc::clone(&hook));
        schedule_tools = schedule_tools.with_arc_write_hook(hook);
    }
    let memory_tools = MemoryTools::new(
        spec.bundle_root.to_path_buf(),
        Arc::clone(&spec.store),
        Arc::clone(&spec.clock),
        Arc::clone(&spec.redactor),
    )
    .with_reader(spec.reader)
    .with_steering(spec.steering);
    let skill_tools = SkillTools::new(spec.skills);
    let cards = cards_of(spec.bundle_root.to_path_buf());
    let wakes = crate::heart::hand_off::wakes_of(Arc::clone(&spec.store));
    let store = Arc::clone(&spec.store);
    let place = Place::new(spec.workspace_root, spec.bundle_root, Some(spec.store));
    let fs = FsTools::new(place.clone());
    let patch = PatchTools::new(place.clone());
    let shell = ShellTools::new(
        place.clone(),
        SandboxSpec::locked_down("workspace"),
        spec.sandbox,
        Arc::clone(&jobs),
    )
    .with_overflow_dir(overflow_dir)
    .with_apart(spec.apart)
    .with_redactor(Arc::clone(&spec.redactor))
    .with_clock(Arc::clone(&spec.clock))
    .with_cards(cards)
    .with_wakes(wakes);
    let ledger = crate::costs::ledger(
        &store,
        &spec.clock,
        Arc::new(NullSink),
        crate::costs::WEB_SEARCH,
    );
    let web = WebTools::new().with_agent_name(&agent_name);
    let mut web_search = WebSearchTools::new()
        .with_agent_name(&agent_name)
        .with_key_provider(Arc::new(DaemonSearchKeyProvider {
            credentials: credentials.clone(),
            redactor: spec.redactor,
        }));
    if let Some(credentials) = credentials {
        web_search = web_search.with_hosted_search(Arc::new(DaemonCopilotSearch {
            credentials,
            clock: Arc::clone(&spec.clock),
            ledger,
            provider: Mutex::new(None),
        }));
    }
    let vision = VisionTools::new(place);
    let mut members: Vec<Arc<dyn ToolExecutor>> = vec![
        Arc::new(schedule_tools),
        Arc::new(memory_tools),
        Arc::new(skill_tools),
        Arc::new(fs),
        Arc::new(patch),
        Arc::new(vision),
        Arc::new(shell),
        Arc::new(web),
        Arc::new(web_search),
    ];
    if spec.desk_home.is_some() {
        daemon_tools.desk_home = spec.desk_home;
        daemon_tools.builtins = daemon_tools
            .descriptors()
            .into_iter()
            .chain(members.iter().flat_map(|tools| tools.descriptors()))
            .map(|d| d.name)
            .collect();
    }
    members.insert(0, Arc::new(daemon_tools));
    members.push(spec.mcp_tools);
    if let Some(home) = spec.messages_home {
        members.push(Arc::new(MessagesTools {
            home,
            store,
            copies: spec.copies,
            kvm: crate::senses::peers::this_kvm,
            clock: spec.clock,
            ear: Arc::new(voice_note_transcriber(&spec.bundle_root.join("state"))),
            wakes: spec.wakes,
        }));
    }
    members.extend(spec.extra);
    (Arc::new(CompositeTools::new(members)), jobs)
}

/// What one turn's sub-agents run with: its model, tools, policy and config. Each turn builds
/// a spawner from its own runtime, and every spawner of a bundle shares the bundle's children:
/// - restart-safe unique IDs (`sub-<ts>-<hex>`),
/// - fail-closed `sandbox_profile` validation,
/// - each child's record saved to `ouro-arc` when it starts and when it reports, with no polling,
/// - each child's steps saved as it goes, so that the next daemon goes on with one that a stopped
///   daemon left `running` ([`crate::Daemon::resume_subagents`]).
pub struct DaemonSubagentRuntime {
    #[cfg(windows)]
    pub foreground: Option<ouro_core::ForegroundScope>,
    pub model: Arc<dyn ModelExecutor>,
    pub tools: Arc<dyn ToolExecutor>,
    pub policy: PolicyEngine,
    pub hooks: Arc<Hooks>,
    pub redactor: Arc<SecretRedactor>,
    pub clock: Arc<dyn Clock>,
    pub rng: Arc<dyn Rng>,
    pub telemetry: Arc<dyn TelemetrySink>,
    pub store: Arc<ArcStore>,
    pub bundle_root: PathBuf,
    pub context_budget: ContextBudget,
    pub base: TurnConfig,
    /// When the evidence in `base` was read, and whose local time it gives.
    pub turn_clock: ouro_core::TurnClock,
    /// The turn these sub-agents stand still with.
    pub turn: Option<CancelToken>,
    pub max_depth: u32,
    /// For whom the turn runs.
    pub asked: AskedBy,
    /// This process is about to end, and the next one goes on with the sub-agents.
    pub leaving: CancelToken,
}

/// Starts a turn's sub-agents in the bundle's shared [`ChildRegistry`], so a later turn of the
/// same conversation can check on, wait for or cancel them; another conversation's children
/// stay out of reach. A child keeps running when the turn that started it ends.
pub struct DaemonSubagentSpawner {
    rt: Arc<DaemonSubagentRuntime>,
    children: Arc<ChildRegistry>,
}

impl DaemonSubagentSpawner {
    pub fn new(rt: DaemonSubagentRuntime) -> Self {
        let children = ChildRegistry::for_store(&rt.store);
        Self {
            rt: Arc::new(rt),
            children,
        }
    }

    /// Marks `interrupted` every sub-agent a stopped daemon process left `running` with no steps to
    /// go on from, and leaves alone the ones this process still runs. Returns the ids it marked.
    pub fn reconcile_interrupted(store: &ArcStore) -> Vec<String> {
        ChildRegistry::for_store(store).reconcile()
    }

    /// Blocks until the sub-agent finishes and returns its result; `None` for an id that names
    /// no child of this spawner's conversation.
    pub fn wait(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.children.wait(&handle.id, self.conversation(), None) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }

    /// Goes on with a sub-agent of this spawner's conversation that a stopped daemon left.
    pub(crate) fn go_on(&self, left: Left, steps: Steps) {
        let cancel = self.scoped(left.cancel);
        let cfg = steps.config(&self.rt.base);
        if let Some(read) = steps.heeds {
            sub_agent_heeds_again(&self.rt.store, self.conversation(), read, &cancel);
        }
        if let Some(message) = &cfg.message
            && let Ok(Some(turn)) = self.rt.store.turn_attempt(message.key())
            && turn.status == TurnStatus::Completed
        {
            message.finish();
        }
        self.run(left.id, steps, left.kept, cfg, cancel);
    }

    fn scoped(&self, cancel: CancelToken) -> CancelToken {
        #[cfg(windows)]
        let cancel = match self.rt.foreground.clone() {
            Some(scope) => cancel.with_foreground_scope(scope),
            None => cancel,
        };
        cancel
    }

    /// Runs sub-agent `id`, which the registry holds, on a thread of its own.
    fn run(
        &self,
        id: String,
        steps: Steps,
        kept: Vec<Value>,
        cfg: TurnConfig,
        cancel: CancelToken,
    ) {
        let now = self.rt.clock.now_ms();
        let (message, session) = (cfg.message.clone(), cfg.session_id.clone());
        let begun = message.clone().map(|message| (message, session.clone()));
        if let Some((message, session)) = &begun {
            message.starts(session);
        }
        let rt = Arc::clone(&self.rt);
        let children = Arc::clone(&self.children);
        let child_id = id.clone();
        let started = std::thread::Builder::new()
            .name(format!("ouro-{id}"))
            .spawn(move || {
                let saves = Saves {
                    rt: &rt,
                    children: &children,
                    id: &child_id,
                };
                let ran = ouro_core::panics::catch(|| run_child(steps, kept, cfg, &cancel, &saves));
                let result = ran.unwrap_or_else(|said| {
                    let why = format!("the sub-agent hit a bug and stopped: {said}");
                    ended(SubagentStatus::Interrupted, why)
                });
                // What it did is known to the conversation only once `subagent_wait` hands over its
                // report.
                if let Some(message) = message
                    && result.status != SubagentStatus::Completed
                {
                    message.lost(&session);
                }
                let finished_at = rt.clock.now_ms();
                rt.telemetry.emit(
                    TelemetryEvent::new("subagents", "subagent_finished", Level::Info, finished_at)
                        .attr("subagent_id", child_id.as_str())
                        .attr("status", status_label(&result.status))
                        .attr("elapsed_ms", finished_at.saturating_sub(now)),
                );
                children.finish(&child_id, result, finished_at);
            });
        if let Err(e) = started {
            if let Some((message, session)) = &begun {
                message.reported(session);
            }
            self.children.finish(
                &id,
                ended(
                    SubagentStatus::Failed,
                    format!("the sub-agent could not start: {e}"),
                ),
                now,
            );
        }
    }

    /// The conversation whose turn this spawner serves: the one whose children it reaches.
    fn conversation(&self) -> &str {
        &self.rt.base.session_id
    }
}

/// A status as records and tools spell it (`completed`, `interrupted`, ...).
fn status_label(status: &SubagentStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Whether `tool` only reads, as the turn loop takes it: one it doesn't know runs with the reads.
pub(crate) fn only_reads(tools: &[ToolDescriptor], tool: &str) -> bool {
    let tool = tools.iter().find(|t| t.name == tool);
    tool.is_none_or(|tool| tool.effect == Effect::Read)
}

fn successful_tool_ids(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

/// Runs a sub-agent from its last saved step, `kept` being the results of the calls that had ended
/// after that, or from its task when it has none.
fn run_child(
    mut steps: Steps,
    kept: Vec<Value>,
    cfg: TurnConfig,
    cancel: &CancelToken,
    saves: &Saves<'_>,
) -> SubagentResult {
    let (rt, id) = (saves.rt, saves.id);
    let spec = steps.spec.clone();
    let mut history = steps.history.clone();
    let goes_on = child_steps::own(&history, id) < history.len();
    if goes_on {
        steps.count_ended(&kept, &cfg);
    }
    let req = crate::TurnRequest::new(&cfg.session_id, &spec.task);
    let tools = rt.tools.descriptors();
    let is_read = |tool: &str| only_reads(&tools, tool);
    let found = crate::resume::find_with(&rt.store, &req, id, &mut history, &is_read, || Ok(kept));
    let opening = match found {
        Ok(Before::Steps { ask, .. }) => ask,
        Ok(Before::Reply(text)) => {
            return SubagentResult {
                evidence_refs: successful_tool_ids(&history),
                usage: steps.used.usage,
                ..ended(SubagentStatus::Completed, text)
            };
        }
        Ok(Before::Nothing) => spec.task.clone(),
        // A sub-agent's approvals are never saved.
        Ok(Before::Approval(_)) => return saves.children.cannot_go_on(id),
        Err(e) => return ended(SubagentStatus::Failed, e.to_string()),
    };
    let mut opening = crate::resume::mark(Message::user_text(opening), id);
    opening.turn_clock = Some(if goes_on {
        child_steps::last_clock(&history, id, &steps)
    } else {
        rt.turn_clock.clone()
    });
    let approvals = MemoryApprovalStore::default();
    let tools = NarrowedTools::new(Arc::clone(&rt.tools), spec.allowed_tools);
    let child_tools = LastCalls::new(Arc::new(tools), rt.leaving.clone());
    let media = SessionMediaExecutor::new(
        rt.model.as_ref(),
        &rt.bundle_root,
        rt.telemetry.as_ref(),
        rt.clock.as_ref(),
    );
    let mut trimmed = crate::TrimmingExecutor::new(
        &media,
        rt.context_budget.clone(),
        &cfg.session_id,
        rt.telemetry.as_ref(),
        rt.clock.as_ref(),
        crate::TurnGuard {
            start: child_steps::own(&history, id),
            attempts: Vec::new(),
            evidence_first: false,
        },
        (
            cfg.trust,
            None,
            crate::outbound_record::TakenSends::of(&history),
        ),
    );
    trimmed.ledger = Some(crate::costs::ledger(
        &rt.store,
        &rt.clock,
        Arc::clone(&rt.telemetry),
        &cfg.session_id,
    ));
    let used = Arc::new(Mutex::new(steps.used));
    let let_go = || saves.children.let_go_of(id);
    let model = Counted {
        inner: &trimmed,
        used: Arc::clone(&used),
        leaving: rt.leaving.clone(),
        let_go: &let_go,
    };
    let used = || *used.lock().unwrap_or_else(PoisonError::into_inner);
    let deps = TurnDeps {
        model: &model,
        tools: &child_tools,
        hooks: &rt.hooks,
        policy: &rt.policy,
        approvals: &approvals,
        telemetry: rt.telemetry.as_ref(),
        redactor: &rt.redactor,
        clock: rt.clock.as_ref(),
        rng: rt.rng.as_ref(),
        cancel,
    };
    let own_jobs = OwnJobs::of_turn(
        &rt.store,
        &rt.redactor,
        &cfg.session_id,
        cancel,
        rt.clock.now_ms(),
    );
    // It answers the turn that started it, which hears the cost itself.
    let mut cost =
        crate::costs::OwnCost::of_turn(&rt.store, rt.clock.as_ref(), &cfg.session_id, false);
    let mut calls = ChildCalls::new(&child_tools.descriptors(), &rt.redactor);
    for at in child_steps::own(&history, id)..history.len() {
        calls.note(&history[..=at]);
    }
    let mut step = |history: &[Message]| {
        steps.used = used();
        saves.step(&mut steps, &cfg, &trimmed.saved(history), &mut calls);
    };
    // One started late in a long turn has that turn's old time from its first request, and one that
    // goes on after a restart has the time it was last given.
    let mut first = true;
    let mut taken_over = None;
    let result = run_turn_observed(
        &deps,
        &cfg,
        &mut history,
        opening,
        TurnObserver {
            on_step_complete: Some(&mut step),
            on_call_end: Some(&mut |result| saves.result(&cfg, result)),
            news: Some(&mut |history, step| {
                step.tool_result |= std::mem::take(&mut first);
                let time = crate::local_time::news_clock(
                    &rt.bundle_root,
                    &rt.redactor,
                    rt.clock.as_ref(),
                    step,
                    false,
                );
                Ok(time
                    .into_iter()
                    .chain(own_jobs.news(history))
                    .chain(cost.news())
                    .collect())
            }),
            taken_over: Some(&mut taken_over),
            ..TurnObserver::default()
        },
    );
    own_jobs.end(&history);
    child_result(
        result,
        &history,
        taken_over,
        used().usage,
        cancel.is_cancelled(),
    )
}

impl SubagentSpawner for DaemonSubagentSpawner {
    fn spawn(
        &self,
        spec: SubagentSpec,
        parent: &ToolContext,
    ) -> Result<SubagentHandle, SpawnError> {
        if parent.subagent_depth + 1 > self.rt.max_depth {
            return Err(SpawnError::DepthLimit);
        }
        if !ALLOWED_SANDBOX_PROFILES.contains(&spec.sandbox_profile.as_str()) {
            return Err(SpawnError::CapabilityEscalation(format!(
                "sandbox_profile:{}",
                spec.sandbox_profile
            )));
        }
        let held: Vec<String> = self
            .rt
            .tools
            .descriptors()
            .into_iter()
            .map(|d| d.name)
            .collect();
        if let Some(missing) = spec.allowed_tools.iter().find(|t| !held.contains(t)) {
            return Err(SpawnError::CapabilityEscalation(missing.clone()));
        }
        let now = self.rt.clock.now_ms();
        let id = format!("sub-{now}-{}", random_hex(self.rt.rng.as_ref(), 4));
        let cancel = self.scoped(CancelToken::new());
        let turn = self.rt.turn.as_ref();
        let heeds = sub_agent_heeds(&self.rt.store, &parent.session_id, turn, &cancel);
        let source = self.children.source(parent, now);
        // Held under the id every lookup of this spawner uses, so it reaches what it starts.
        self.children.start(
            &id,
            self.conversation(),
            cancel.clone(),
            json!({
                "id": id,
                "task": spec.task,
                "tools": spec.allowed_tools,
                "sandbox_profile": spec.sandbox_profile,
                "started_at_ms": now,
            }),
            source,
        );

        let mut cfg = self.rt.base.clone();
        cfg.bundle_id = parent.bundle_id.clone();
        cfg.session_id = format!("{}/{id}", parent.session_id);
        cfg.trust = parent.trust.min(self.rt.base.trust);
        cfg.subagent_depth = parent.subagent_depth + 1;
        cfg.step_budget = spec.max_steps;
        cfg.token_budget = spec.max_tokens;
        cfg.deadline_ms = spec.timeout_ms.map(|ms| now.saturating_add(ms));
        let steps = Steps::new(spec, &cfg, self.rt.asked.clone(), heeds);
        // Before its first step, so that one cut off in it is started again from its task.
        let opening = serde_json::to_value(&steps).unwrap_or_default();
        self.children.save_steps(&id, opening, true);
        self.run(id.clone(), steps, Vec::new(), cfg, cancel);
        Ok(SubagentHandle { id })
    }

    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.state(handle) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }

    fn cancel(&self, handle: &SubagentHandle) -> bool {
        self.children.cancel(&handle.id, self.conversation())
    }

    fn beats(&self, handle: &SubagentHandle) -> u64 {
        self.children.beats(&handle.id, self.conversation())
    }

    fn state(&self, handle: &SubagentHandle) -> SubagentState {
        self.children.state(&handle.id, self.conversation())
    }

    fn leaving(&self) -> bool {
        self.rt.leaving.is_cancelled()
    }

    fn left(&self, handle: &SubagentHandle) -> bool {
        self.children.is_left(&handle.id)
    }

    /// Sleeps until the child reports or `timeout` passes, woken by the report itself rather
    /// than by polling, so `subagent_wait` answers the moment the child is done.
    fn wait_timeout(&self, handle: &SubagentHandle, timeout: Duration) -> SubagentState {
        self.children
            .wait(&handle.id, self.conversation(), Some(timeout))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod web_search_wiring_tests {
    use super::*;
    use crate::credentials::{KeychainBackend, MemoryKeychain, provider_env_keys};
    use ouro_core::SystemClock;

    fn creds(
        keychain: Arc<MemoryKeychain>,
        redactor: &Arc<SecretRedactor>,
    ) -> Arc<CredentialManager> {
        Arc::new(
            CredentialManager::new("search-agent", Arc::clone(redactor)).with_keychain(keychain),
        )
    }

    #[test]
    fn a_kept_receipt_of_a_message_only_handed_over_does_not_say_it_was_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let input = json!({"sense": "teams", "conversation_id": "club", "text": "on my way"});
        for (call, kept) in [
            ("handed", json!({"handed": true, "via": "studio"})),
            (
                "sent",
                json!({"delivered": true, "external_message_id": "t1"}),
            ),
        ] {
            let key = sent_key("s1", call, &input).unwrap();
            store.record_sent_elsewhere(&key, &kept, 1).unwrap();
            let said = sent_receipt(&store, "s1", "turn", None, call, &input).unwrap();
            let said: Value = serde_json::from_str(&said.unwrap()).unwrap();
            assert_eq!(said["delivered"] == true, call == "sent", "{said}");
            assert_eq!(said["handed"] == true, call == "handed", "{said}");
        }
    }

    /// A Mac that is very full can hold a text for minutes after Messages took it.
    #[test]
    fn a_text_not_known_to_have_arrived_says_so_and_still_counts_as_sent() {
        let input = json!({"sense": "imessage", "conversation_id": "chat", "text": "on my way"});
        for (at, confirmed) in [(ouro_sense_sdk::DELIVERY_UNCONFIRMED, false), (7, true)] {
            let said = said_receipt(
                &input,
                &json!({"external_message_id": "m1", "delivered_at": at}),
            );
            assert_eq!(said["delivered"], true, "it went: {said}");
            assert_eq!(said["confirmed"] == false, !confirmed, "{said}");
            assert_eq!(said["note"].is_string(), !confirmed, "{said}");
            assert_eq!(said["delivered_at"].as_u64(), confirmed.then_some(7));
            assert!(crate::Delivered::from_receipt(&input, &said).is_some());
        }
    }

    #[test]
    fn search_keys_come_from_where_ouro_auth_stores_them() {
        let redactor = Arc::new(SecretRedactor::new());
        let creds = creds(Arc::new(MemoryKeychain::new()), &redactor);
        let keys = DaemonSearchKeyProvider {
            credentials: Some(Arc::clone(&creds)),
            redactor: Arc::clone(&redactor),
        };
        assert_eq!(keys.get_key("SOMETHING_ELSE"), None);
        creds.store("tavily", "  tvly-test-key-123  ").unwrap();
        creds.store("brave-search", "brave-test-key-456").unwrap();
        assert_eq!(
            keys.get_key(ENV_TAVILY_API_KEY).as_deref(),
            Some("tvly-test-key-123")
        );
        assert_eq!(
            keys.get_key(ENV_BRAVE_SEARCH_API_KEY).as_deref(),
            Some("brave-test-key-456")
        );
        assert!(
            !redactor
                .redact("key tvly-test-key-123")
                .contains("tvly-test-key-123")
        );
        assert!(provider_env_keys("tavily").contains(&"TAVILY_API_KEY".to_string()));
        assert!(provider_env_keys("brave-search").contains(&"BRAVE_SEARCH_API_KEY".to_string()));

        let no_store = DaemonSearchKeyProvider {
            credentials: None,
            redactor,
        };
        let _ = no_store.get_key(ENV_TAVILY_API_KEY);
    }

    /// Refuses one token, and searches with any other.
    fn copilot_refusing(refused: &'static str) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let mut client = BufReader::new(client.unwrap());
                let (mut head, mut length) = (String::new(), 0);
                while !head.ends_with("\r\n\r\n") {
                    let at = head.len();
                    client.read_line(&mut head).unwrap();
                    let line = head[at..].to_ascii_lowercase();
                    if let Some(n) = line.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                client.read_exact(&mut vec![0; length]).unwrap();
                let hits = r#"[{"title": "Found", "url": "https://found.example/"}]"#;
                let text = json!([{"type": "output_text", "text": hits}]);
                let body = json!({"output": [{"type": "message", "content": text}]}).to_string();
                let (status, body) = if head.contains(refused) {
                    ("401 Unauthorized", "Bad credentials".to_string())
                } else {
                    ("200 OK", body)
                };
                let length = body.len();
                let _ = write!(
                    client.get_mut(),
                    "HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                );
            }
        });
        url
    }

    fn search_ledger(store: &Arc<ArcStore>) -> Arc<dyn ouro_core::exec::ModelCallLog> {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        crate::costs::ledger(store, &clock, Arc::new(NullSink), crate::costs::WEB_SEARCH)
    }

    #[test]
    fn copilot_search_moves_to_the_second_sign_in_when_the_first_is_refused() {
        let url = copilot_refusing("gho_refused");
        let credentials = creds(
            Arc::new(MemoryKeychain::new()),
            &Arc::new(SecretRedactor::new()),
        );
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open(&dir.path().join("arc.sqlite3")).unwrap());
        let search = DaemonCopilotSearch {
            credentials: Arc::clone(&credentials),
            clock: Arc::new(SystemClock),
            ledger: search_ledger(&store),
            provider: Mutex::new(None),
        };
        let signs_in = |name: &str, token: &str| {
            let secret = json!({"token": token, "base_url": url}).to_string();
            credentials.store(name, &secret).unwrap();
            credentials.forget(name);
        };
        signs_in("github-copilot", "gho_refused");
        let err = search.search("q", 5).unwrap_err();
        assert!(err.contains("401"), "{err}");
        signs_in(SECOND_COPILOT, "ghu_works");
        let hits = search.search("q", 5).unwrap();
        assert_eq!(hits[0].url, "https://found.example/");
        assert!(!credentials.sign_ins(0)[0]["refused"].is_null());
        let calls = store.spent_since(0).unwrap();
        let second = Some(SECOND_COPILOT);
        let found = calls.iter().find(|call| call.account.as_deref() == second);
        assert_eq!(found.unwrap().job, crate::costs::WEB_SEARCH);
    }

    #[test]
    fn copilot_search_uses_the_agents_github_copilot_credential() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open(&dir.path().join("arc.sqlite3")).unwrap());
        let redactor = Arc::new(SecretRedactor::new());
        let keychain = Arc::new(MemoryKeychain::new());
        let search = DaemonCopilotSearch {
            credentials: creds(Arc::clone(&keychain), &redactor),
            clock: Arc::new(SystemClock),
            ledger: search_ledger(&store),
            provider: Mutex::new(None),
        };
        let err = search.search("q", 5).unwrap_err();
        assert_eq!(err, "no github-copilot credential");

        keychain
            .set(
                "ouroboros-v2.search-agent",
                "providers/github-copilot",
                "{\"base_url\": \"https://api.enterprise.githubcopilot.com\"}",
            )
            .unwrap();
        let err = search.provider().err().unwrap();
        assert!(err.contains("unusable"), "{err}");

        keychain
            .set(
                "ouroboros-v2.search-agent",
                "providers/github-copilot",
                "{\"token\": \"gho_test_copilot_token\", \"base_url\": \"https://api.enterprise.githubcopilot.com\"}",
            )
            .unwrap();
        // `ouro-v2 auth` stored it and told the daemon.
        search.credentials.forget("github-copilot");
        let first = search.provider().unwrap();
        let second = search.provider().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        search.credentials.forget("github-copilot");
        assert!(!Arc::ptr_eq(&first, &search.provider().unwrap()));
        assert!(
            !redactor
                .redact("gho_test_copilot_token")
                .contains("gho_test")
        );
    }
}
