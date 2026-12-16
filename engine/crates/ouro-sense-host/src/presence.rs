//! Presence: a person who writes to the agent hears back within seconds, even while the turn
//! answering them is deep in long tool calls.
//!
//! The host watches every running turn. When a person's message (the one the turn answers, a
//! follow-up that steered it, or one waiting behind it from the same person) has gone
//! [`PresencePolicy::window_ms`] with nothing sent to their conversation, the host sends a
//! short, honest reply of its own, and does so at once when a follow-up arrives while a tool
//! call has run longer than [`PresencePolicy::long_tool_ms`]. The turn's runner writes it with
//! a quick tool-less model call ([`crate::runner::TurnRunner::presence_reply`], usually
//! [`write_with_model`]) grounded in the person's unanswered words, the last few messages of
//! the conversation and the turn's live step log; when the model can't answer in time the host
//! sends [`fallback`] instead. The reply is journaled like any other send, the turn is told
//! what was said ([`note_for_turn`]) so its answer doesn't repeat it, and nothing more is sent
//! once the turn has finished.
//!
//! It never speaks for the agent where that would surprise anyone: not while outbound is
//! paused, not past the notice rate limit, not to strangers, not on transports where a quick
//! text makes no sense ([`PresencePolicy::quiet_transports`]), and in a group only to the
//! person who addressed the agent (`transport_meta.bot_mentioned`). The step log reaches the
//! model only for people trusted with that detail ([`PresencePolicy::detail_trust`]).
//!
//! While a turn runs the host also keeps the conversation's typing indicator on, starting it
//! again after any send (some senses clear it when a message goes out) and every
//! [`PresencePolicy::typing_refresh_ms`].

use ouro_core::exec::{
    CancelToken, ModelExecutor, ModelRequest, StepNote, SystemBlock, Trust, collect_response,
};
use ouro_core::message::{Message, Role};
use std::time::Duration;

/// When and how the host speaks for a busy turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresencePolicy {
    /// Off sends no presence replies (the typing indicator is still kept on).
    pub enabled: bool,
    /// How long a person's message may go with nothing sent to their conversation while its
    /// turn runs before the host replies.
    pub window_ms: u64,
    /// A follow-up that arrives while a tool call has run at least this long gets its reply at
    /// once.
    pub long_tool_ms: u64,
    /// How often the typing indicator is started again while a turn runs.
    pub typing_refresh_ms: u64,
    /// How long the model may take to write a reply before the host sends [`fallback`].
    pub compose_timeout: Duration,
    /// The most presence replies one turn sends.
    pub max_per_turn: u32,
    /// Transports that never get presence replies (mail, voice, agent-to-agent).
    pub quiet_transports: Vec<String>,
    /// The least effective trust a person needs to get a presence reply.
    pub min_trust: Trust,
    /// The least effective trust for which the reply may say what the turn is doing.
    pub detail_trust: Trust,
    /// How often the host's own thread looks for turns that need a reply or a typing refresh.
    /// `None` starts no thread, leaving it to callers of
    /// [`crate::host::Host::poll_presence`] (a follow-up still gets its reply at once).
    pub tick: Option<Duration>,
}

impl Default for PresencePolicy {
    /// A reply after 20 seconds, or at once for a follow-up during a tool call of 10 seconds or
    /// more; at most three a turn; checked every second.
    fn default() -> Self {
        Self {
            enabled: true,
            window_ms: 20_000,
            long_tool_ms: 10_000,
            typing_refresh_ms: 60_000,
            compose_timeout: Duration::from_secs(8),
            max_per_turn: 3,
            quiet_transports: ["mail", "a2a", "ahp", "voice_pstn", "voice_sip"]
                .into_iter()
                .map(String::from)
                .collect(),
            min_trust: Trust::Acquaintance,
            detail_trust: Trust::Friend,
            tick: Some(Duration::from_secs(1)),
        }
    }
}

/// Why the host is replying now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceReason {
    /// A message waited [`PresencePolicy::window_ms`].
    Window,
    /// A follow-up arrived while a tool call had run [`PresencePolicy::long_tool_ms`].
    LongTool,
}

impl PresenceReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::LongTool => "long_tool",
        }
    }
}

/// What a presence reply is written from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceBrief {
    /// The agent's name.
    pub agent: String,
    /// The session the turn runs in, for runners that read its history.
    pub session_id: String,
    /// The person's name when a friend record knows them.
    pub person: Option<String>,
    /// Their messages nothing has answered yet, oldest first.
    pub unanswered: Vec<String>,
    /// The turn's recent tool calls, oldest first; empty when the person isn't trusted with
    /// that detail.
    pub steps: Vec<StepNote>,
    /// When the turn started and the time now, on the host's clock.
    pub turn_started_ms: u64,
    pub now_ms: u64,
    /// Presence replies this turn already sent, oldest first.
    pub already_said: Vec<String>,
    pub reason: PresenceReason,
}

/// How many recent conversation messages a presence prompt shows.
pub const RECENT_MESSAGES: usize = 6;
/// The longest a presence reply may be, in characters.
pub const MAX_REPLY_CHARS: usize = 400;
const RECENT_CHARS: usize = 300;

/// The reply the host sends when no model wrote one: true, short, and never more specific
/// than the brief allows.
pub fn fallback(brief: &PresenceBrief) -> String {
    let got = if brief.unanswered.len() > 1 {
        "Got your messages."
    } else {
        "Got your message."
    };
    match running(brief) {
        Some(step) => format!(
            "{got} I'm still working on it ({} has been running for {}), and I'll reply \
             properly as soon as it's done.",
            step.tool,
            duration(brief.now_ms.saturating_sub(step.started_ms))
        ),
        None => {
            format!("{got} I'm still working on it and will reply properly as soon as I'm done.")
        }
    }
}

/// The step still running, if any.
fn running(brief: &PresenceBrief) -> Option<&StepNote> {
    brief.steps.iter().rev().find(|s| s.ended_ms.is_none())
}

/// How every note the host leaves a turn about a presence reply begins.
pub const NOTE_PREFIX: &str = "[Note from your host, not from the person:";

/// What the host tells the running turn after it spoke for it.
pub fn note_for_turn(sent: &str) -> String {
    format!(
        "{NOTE_PREFIX} while you were working, it already sent them this on your behalf: \
         \"{sent}\". Don't repeat it. Carry on, and answer anything new they said.]"
    )
}

/// The system and user text of the presence prompt. `recent` is the conversation so far, of
/// which the last [`RECENT_MESSAGES`] with words are shown.
pub fn prompt(brief: &PresenceBrief, recent: &[Message]) -> (String, String) {
    let system = format!(
        "You are {agent}. Someone you're helping wrote to you while you're partway through \
         working for them, and that work is still running. Write the short message they get \
         right now, so they know you heard them.\n\
         - One or two short sentences, plain text, no markdown, in your usual voice.\n\
         - Respond to what they actually said. If their latest message can be answered from \
         the conversation alone, answer it briefly; if it changes what they want, say you'll \
         take it into account.\n\
         - Say plainly what you're doing right now, from the work log, in everyday words. \
         Don't paste commands, paths, hostnames or IDs.\n\
         - Only claim what the log shows: nothing is done unless it finished there, and don't \
         promise a time.\n\
         - Don't repeat anything you already told them while working.\n\
         - Write only the message.",
        agent = brief.agent
    );
    let person = brief.person.as_deref().unwrap_or("Them");
    let mut user = String::new();
    let lines: Vec<String> = recent
        .iter()
        .filter_map(|m| {
            let text = one_line(&m.text(), RECENT_CHARS);
            (!text.is_empty() && !text.starts_with(NOTE_PREFIX)).then(|| match m.role {
                Role::User => format!("{person}: {text}"),
                Role::Assistant => format!("You: {text}"),
            })
        })
        .collect();
    if !lines.is_empty() {
        user.push_str("The conversation so far (oldest first):\n");
        let skip = lines.len().saturating_sub(RECENT_MESSAGES);
        for line in &lines[skip..] {
            user.push_str(line);
            user.push('\n');
        }
        user.push('\n');
    }
    user.push_str("Their messages you haven't answered yet (oldest first):\n");
    for words in &brief.unanswered {
        user.push_str(&format!("- {}\n", one_line(words, RECENT_CHARS)));
    }
    let elapsed = duration(brief.now_ms.saturating_sub(brief.turn_started_ms));
    user.push_str(&format!(
        "\nYour work right now (you started {elapsed} ago):\n"
    ));
    if brief.steps.is_empty() {
        user.push_str("- still working on their request\n");
    }
    for step in &brief.steps {
        let what = if step.gist.is_empty() {
            step.tool.clone()
        } else {
            format!("{} ({})", step.tool, step.gist)
        };
        let state = match step.ended_ms {
            None => format!(
                "running for {}",
                duration(brief.now_ms.saturating_sub(step.started_ms))
            ),
            Some(end) => format!(
                "finished after {}",
                duration(end.saturating_sub(step.started_ms))
            ),
        };
        user.push_str(&format!("- {what}: {state}\n"));
    }
    if !brief.already_said.is_empty() {
        user.push_str("\nYou already told them while working:\n");
        for said in &brief.already_said {
            user.push_str(&format!("- \"{said}\"\n"));
        }
    }
    (system, user)
}

/// Writes a presence reply with one tool-less call to `model`, or `None` when the model fails,
/// is cancelled, or says nothing usable. Runners call this from
/// [`crate::runner::TurnRunner::presence_reply`].
pub fn write_with_model(
    model: &dyn ModelExecutor,
    lane: &str,
    model_name: &str,
    brief: &PresenceBrief,
    recent: &[Message],
    cancel: &CancelToken,
) -> Option<String> {
    let (system, user) = prompt(brief, recent);
    let mut req = ModelRequest::new(lane, model_name, vec![Message::user_text(user)]);
    req.system = vec![SystemBlock::plain(system)];
    req.max_tokens = 300;
    let response = model
        .complete(&req, cancel)
        .and_then(collect_response)
        .ok()?;
    if cancel.is_cancelled() {
        return None;
    }
    clean(&response.text())
}

/// A model's reply made fit to send: one paragraph, no wrapping quotes, at most
/// [`MAX_REPLY_CHARS`]. `None` when nothing is left.
pub fn clean(raw: &str) -> Option<String> {
    let text = raw.trim().trim_matches('"').trim();
    let text = one_line(text, MAX_REPLY_CHARS);
    (!text.is_empty()).then_some(text)
}

/// `raw` on one line, cut to `max` characters.
fn one_line(raw: &str, max: usize) -> String {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// A wait in everyday words: `45s`, `3m 10s`, `1h 5m`.
pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 if s.is_multiple_of(60) => format!("{}m", s / 60),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

/// Whether a person in a group chat addressed the agent, as their sense reports it.
pub fn addressed_in_group(meta: &serde_json::Value) -> bool {
    ["bot_mentioned", "addressed_to_agent"]
        .iter()
        .any(|k| meta.get(*k).and_then(serde_json::Value::as_bool) == Some(true))
}

/// The host's presence thread: looks every tick while any turn runs, and sleeps while none
/// does.
pub(crate) struct Ticker {
    shared: std::sync::Arc<TickShared>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[derive(Default)]
struct TickShared {
    state: std::sync::Mutex<TickState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct TickState {
    busy: bool,
    /// Counts wakes, so a look that found nothing never hides a turn that started during it.
    wakes: u64,
    stopped: bool,
}

impl TickShared {
    fn state(&self) -> std::sync::MutexGuard<'_, TickState> {
        crate::link::lock(&self.state)
    }

    /// Sleeps while no turn runs, then for one `tick`. Returns the wake count it saw, or
    /// `None` once the host stops.
    fn next_look(&self, tick: Duration) -> Option<u64> {
        let state = self.state();
        let state = self
            .cv
            .wait_while(state, |s| !s.stopped && !s.busy)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped {
            return None;
        }
        let (state, _) = self
            .cv
            .wait_timeout_while(state, tick, |s| !s.stopped)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (!state.stopped).then_some(state.wakes)
    }
}

impl Ticker {
    pub(crate) fn new() -> Self {
        Self {
            shared: std::sync::Arc::default(),
            thread: std::sync::Mutex::new(None),
        }
    }

    /// Says a turn is running, starting the thread the first time: it calls `poll` every
    /// `tick` until `poll` says no turn runs (`Some(false)`), then sleeps until the next wake.
    /// `poll` returns `None` once the host is gone, which ends the thread.
    pub(crate) fn wake(
        &self,
        tick: Duration,
        mut poll: impl FnMut() -> Option<bool> + Send + 'static,
    ) -> std::io::Result<()> {
        {
            let mut state = self.shared.state();
            if state.stopped {
                return Ok(());
            }
            state.busy = true;
            state.wakes += 1;
        }
        self.shared.cv.notify_all();
        let mut thread = crate::link::lock(&self.thread);
        if thread.is_some() {
            return Ok(());
        }
        let shared = std::sync::Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("ouro-presence".into())
            .spawn(move || {
                while let Some(seen) = shared.next_look(tick) {
                    let Some(busy) = poll() else { break };
                    let mut state = shared.state();
                    if !busy && state.wakes == seen {
                        state.busy = false;
                    }
                }
            })?;
        *thread = Some(handle);
        Ok(())
    }

    /// Stops the thread for good and waits for a look in progress to finish.
    pub(crate) fn stop(&self) {
        self.shared.state().stopped = true;
        self.shared.cv.notify_all();
        let Some(handle) = crate::link::lock(&self.thread).take() else {
            return;
        };
        if handle.thread().id() != std::thread::current().id() {
            let _ = handle.join();
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        // Never joined here: the host's last handle may be the one its own thread holds.
        self.shared.state().stopped = true;
        self.shared.cv.notify_all();
    }
}
