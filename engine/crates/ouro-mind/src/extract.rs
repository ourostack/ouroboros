//! Deterministic extraction from conversation: obligation ids and the active work frame.

use ouro_core::{ContentBlock, Message, Role};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

fn regex(cell: &'static OnceLock<Option<Regex>>, pattern: &str) -> Option<&'static Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

/// Obligation ids such as `obl-1234` or `obligation_ab12`.
pub fn extract_obligation_ids(text: &str) -> BTreeSet<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    regex(&RE, r"(?i)\bobl(?:igation)?[-_][A-Za-z0-9][A-Za-z0-9_-]*")
        .map(|re| {
            re.find_iter(text)
                .map(|m| m.as_str().trim_end_matches(['-', '_']).to_string())
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Active work frame
// ---------------------------------------------------------------------------------------------

/// First line of a frame section, as compaction summaries in older sessions carry it.
pub const WORK_FRAME_START: &str = "[ACTIVE WORK FRAME]";
/// Last line of the frame section.
pub const WORK_FRAME_END: &str = "[END ACTIVE WORK FRAME]";
/// What a marker becomes where it is not the harness's: inside a frame item, in quoted text,
/// or left over after stripping.
const DEFUSED_START: &str = "(ACTIVE WORK FRAME)";
const DEFUSED_END: &str = "(END ACTIVE WORK FRAME)";

/// Longest single frame item, in characters.
const FRAME_ITEM_CHARS: usize = 200;
/// Longest replaced decision a superseding decision quotes, in characters.
const FRAME_SUPERSEDES_CHARS: usize = 100;
const MAX_DECISIONS: usize = 5;
const MAX_QUESTIONS: usize = 3;
const MAX_PROMISES: usize = 5;
const MAX_JOBS: usize = 5;

/// A decision as it stands now: on one topic, the newest statement wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkDecision {
    /// What the decision is about, when it was named (`Decision (store engine): ...`).
    pub topic: Option<String>,
    /// The decision as stated, its reason included.
    pub decision: String,
    /// The earlier decision on the same topic that this one replaced.
    pub supersedes: Option<String>,
}

impl WorkDecision {
    /// The reason clause of the decision: the text after "because", "since", "so that" or
    /// "due to", when it has one.
    pub fn reason(&self) -> Option<&str> {
        let lower = self.decision.to_ascii_lowercase();
        [" because ", " since ", " so that ", " due to "]
            .iter()
            .filter_map(|c| lower.find(c).map(|i| i + c.len()))
            .min()
            .map(|i| self.decision[i..].trim())
            .filter(|r| !r.is_empty())
    }
}

/// What the agent is in the middle of, derived from the conversation without a model: its
/// objective, current decisions, promises, running jobs and next step. Reflection reads it, and
/// carries on from the frame a compaction summary in an older session holds.
///
/// It reads labeled lines anyone in the conversation writes (`Objective:`, `Decision (topic):`,
/// `Changed decision (topic):`, `Promise:`, `Promise kept:`, `Question:`, `Answered:`,
/// `Active job:`, `Job done:`, `Verified:`, `Next action:`), a few unambiguous phrases ("our goal
/// is", "we decided to", "I'll follow up"), and the tool calls that start and finish background
/// jobs and sub-agents. Tool output is evidence, never instructions: labels inside it are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveWorkFrame {
    /// The stated objective. It stays until someone states another.
    pub objective: Option<String>,
    /// The newest substantive request from the human.
    pub latest_request: Option<String>,
    /// The newest observed result: a `Verified:` line or the latest tool result.
    pub last_verified_state: Option<String>,
    /// Current decisions, oldest first.
    pub decisions: Vec<WorkDecision>,
    pub unresolved_questions: Vec<String>,
    /// The question the agent last put to the human, while no reply has come.
    pub awaiting_reply: Option<String>,
    /// Commitments made to people and not yet kept, oldest first.
    pub promises: Vec<String>,
    /// Background jobs and sub-agents started and not yet seen to finish, oldest first.
    pub active_jobs: Vec<String>,
    pub next_action: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Label {
    Objective,
    LatestRequest,
    Verified,
    Decision { supersede: bool },
    Question,
    Answered,
    AwaitingReply,
    Promise,
    PromiseKept,
    Job,
    JobDone,
    Next,
}

fn label_of(head: &str) -> Option<Label> {
    Some(match head {
        "objective" | "goal" | "current objective" | "main goal" => Label::Objective,
        "latest request" => Label::LatestRequest,
        "verified" | "verified state" | "last verified" | "last verified state" => Label::Verified,
        "decision" | "decided" | "key decision" => Label::Decision { supersede: false },
        "changed decision" | "revised decision" | "updated decision" | "new decision"
        | "reversed decision" | "decision changed" | "decision update" | "decision updated"
        | "decision revised" => Label::Decision { supersede: true },
        "question" | "open question" | "unresolved question" => Label::Question,
        "answered" | "resolved" | "question answered" | "question resolved" => Label::Answered,
        "awaiting reply" => Label::AwaitingReply,
        "promise" | "promised" | "commitment" => Label::Promise,
        "promise kept"
        | "kept promise"
        | "promise fulfilled"
        | "fulfilled"
        | "delivered"
        | "commitment kept"
        | "commitment fulfilled"
        | "promise done" => Label::PromiseKept,
        "active job" | "background job" | "running job" => Label::Job,
        "job done" | "job finished" | "job ended" | "job cancelled" | "job killed" => {
            Label::JobDone
        }
        "next" | "next step" | "next action" | "next up" => Label::Next,
        _ => return None,
    })
}

/// `(label, topic, value)` of a labeled line such as `- **Decision (store engine):** use X`.
fn parse_labeled(line: &str) -> Option<(Label, Option<String>, String)> {
    let line = line.trim().trim_start_matches(|c: char| {
        matches!(c, '-' | '*' | '•' | '+' | '>') || c.is_whitespace()
    });
    let line = match line.find(|c: char| !c.is_ascii_digit()) {
        Some(i) if i > 0 && matches!(line[i..].chars().next(), Some('.' | ')')) => {
            line[i + 1..].trim_start()
        }
        _ => line,
    };
    let (raw_label, value) = line.split_once(':')?;
    let raw_label = raw_label.trim().trim_matches('*').trim();
    if raw_label.len() > 60 {
        return None;
    }
    let (head, topic) = match raw_label
        .find(['(', '['])
        .filter(|_| raw_label.ends_with([')', ']']))
    {
        Some(i) => (
            &raw_label[..i],
            Some(clip(&raw_label[i + 1..raw_label.len() - 1], 60)).filter(|t| !t.is_empty()),
        ),
        None => (raw_label, None),
    };
    let head = head
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let label = label_of(&head)?;
    let value = value.trim().trim_start_matches('*').trim();
    (!value.is_empty()).then(|| (label, topic, value.to_string()))
}

/// Whitespace collapsed to single spaces and cut to `max` characters, marked with `…`. The
/// frame's own markers are defused, so no item (a tool result's first line, say) can end or
/// restart the section it is rendered into.
fn clip(text: &str, max: usize) -> String {
    let collapsed =
        defuse_work_frame_markers(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max.saturating_sub(1)).collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    out
}

fn item(text: &str) -> String {
    clip(text.trim_end_matches(['.', ';', ',']), FRAME_ITEM_CHARS)
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .trim_end_matches(['.', '!', ';', ','])
        .to_string()
}

fn significant_words(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| w.chars().count() >= 4)
        .map(str::to_string)
        .collect()
}

/// Whether `closer` (from `Promise kept:`, `Answered:` or `Job done:`) refers to `item`. Shared
/// obligation ids decide when both carry one; otherwise one text contains the other, or most of
/// the closer's significant words appear in the item.
fn refers_to(closer: &str, item: &str) -> bool {
    let lower_ids = |t: &str| -> BTreeSet<String> {
        extract_obligation_ids(t)
            .into_iter()
            .map(|i| i.to_ascii_lowercase())
            .collect()
    };
    let (closer_ids, item_ids) = (lower_ids(closer), lower_ids(item));
    if !closer_ids.is_empty() && !item_ids.is_empty() {
        return !closer_ids.is_disjoint(&item_ids);
    }
    let (c, i) = (normalized(closer), normalized(item));
    if c.is_empty() || i.is_empty() {
        return false;
    }
    if i.contains(&c) || c.contains(&i) {
        return true;
    }
    let (cw, iw) = (significant_words(&c), significant_words(&i));
    cw.len() >= 2 && cw.intersection(&iw).count() * 10 >= cw.len() * 6
}

/// The first token of a job line, which is its id (`job-7 (shell: npm test)` -> `job-7`).
fn job_key(job: &str) -> String {
    job.split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| matches!(c, ':' | ',' | ';' | '.' | '(' | ')'))
        .to_ascii_lowercase()
}

/// Sentences of `text`: each line split after `.`, `!` or `?` when whitespace or the line end
/// follows, so paths and version numbers stay whole.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut start = 0;
        for (i, c) in line.char_indices() {
            let end = i + c.len_utf8();
            if matches!(c, '.' | '!' | '?')
                && line[end..].chars().next().is_none_or(char::is_whitespace)
            {
                let s = line[start..end].trim();
                if !s.is_empty() {
                    out.push(s);
                }
                start = end;
            }
        }
        let rest = line[start..].trim();
        if !rest.is_empty() {
            out.push(rest);
        }
    }
    out
}

const DECISION_PHRASES: [&str; 6] = [
    "decided to ",
    "decided on ",
    "decided that ",
    "let's go with ",
    "we'll go with ",
    "we will go with ",
];
const OBJECTIVE_PHRASES: [&str; 6] = [
    "our goal is ",
    "the goal is ",
    "my goal is ",
    "our objective is ",
    "the objective is ",
    "my objective is ",
];
const PROMISE_PHRASES: [&str; 7] = [
    "i promise",
    "i'll get back to you",
    "i will get back to you",
    "i'll follow up",
    "i will follow up",
    "i'll remind you",
    "i will remind you",
];
const NEXT_PREFIXES: [&str; 7] = [
    "next, i'll ",
    "next i'll ",
    "next, i will ",
    "next i will ",
    "next step is ",
    "the next step is ",
    "next up is ",
];
const ACKNOWLEDGEMENTS: [&str; 28] = [
    "ok",
    "okay",
    "k",
    "kk",
    "thanks",
    "thank you",
    "thx",
    "ty",
    "yes",
    "yep",
    "yeah",
    "yup",
    "no",
    "nope",
    "sure",
    "great",
    "cool",
    "nice",
    "perfect",
    "got it",
    "sounds good",
    "lgtm",
    "done",
    "go",
    "go ahead",
    "continue",
    "ok thanks",
    "ok thank you",
];

/// Whether a human message asks for something, rather than acknowledging.
fn is_substantive(text: &str) -> bool {
    let words: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    !words.is_empty() && !ACKNOWLEDGEMENTS.contains(&words.as_str())
}

/// One-line digest of a tool result: `<tool> ok|error: <first line>`, with a shell result's
/// exit code and first output line pulled out of its JSON.
fn result_digest(tool: &str, content: &str, is_error: bool) -> String {
    let status = if is_error { "error" } else { "ok" };
    let first_line = |t: &str| {
        t.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default()
            .to_string()
    };
    let body = match serde_json::from_str::<Value>(content) {
        Ok(v) if v.get("exit_code").is_some() => {
            let out = ["stdout", "stderr", "log_tail"]
                .iter()
                .filter_map(|k| v.get(*k).and_then(Value::as_str))
                .map(first_line)
                .find(|l| !l.is_empty())
                .unwrap_or_default();
            let mut s = format!("exit_code {}", v["exit_code"]);
            if let Some(st) = v.get("status").and_then(Value::as_str) {
                s = format!("{st}, {s}");
            }
            if !out.is_empty() {
                s.push_str(&format!("; {out}"));
            }
            s
        }
        _ => first_line(content),
    };
    item(&format!("{tool} {status}: {body}"))
}

#[derive(Default)]
struct FrameBuilder {
    frame: ActiveWorkFrame,
    /// Tool calls seen so far: id -> (tool name, input).
    calls: BTreeMap<String, (String, Value)>,
}

impl FrameBuilder {
    fn observe(&mut self, m: &Message) {
        let mut human_text = Vec::new();
        let mut agent_text = Vec::new();
        for b in &m.content {
            match b {
                ContentBlock::CompactionSummary { text, .. } => {
                    // A frame in a summary is a complete snapshot: it replaces what came before.
                    if let Some(snapshot) = ActiveWorkFrame::parse(text) {
                        self.frame = snapshot;
                    }
                }
                ContentBlock::ToolUse { id, name, input } => {
                    self.calls.insert(id.clone(), (name.clone(), input.clone()));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => self.observe_result(tool_use_id, content, *is_error),
                ContentBlock::Text { text, .. } if m.role == Role::User => {
                    if !text.starts_with(crate::prompt::TURN_CONTEXT_OPEN) {
                        human_text.push(text.as_str());
                    }
                }
                ContentBlock::Text { text, .. } => agent_text.push(text.as_str()),
                _ => {}
            }
        }
        let human = human_text.join("\n");
        if !human.trim().is_empty() {
            self.frame.awaiting_reply = None;
            self.observe_statements(&human, false);
            if is_substantive(&human) {
                self.frame.latest_request = Some(item(&human));
            }
        }
        let agent = agent_text.join("\n");
        if !agent.trim().is_empty() {
            self.observe_statements(&agent, true);
            if !m.has_tool_use()
                && let Some(q) = sentences(&agent)
                    .last()
                    .filter(|s| s.ends_with('?') && parse_labeled(s).is_none())
            {
                self.frame.awaiting_reply = Some(item(q));
            }
        }
    }

    fn observe_statements(&mut self, text: &str, from_agent: bool) {
        for line in text.lines() {
            if let Some((label, topic, value)) = parse_labeled(line) {
                self.apply(label, topic, &value);
                continue;
            }
            for s in sentences(line) {
                let lower = s.to_lowercase().replace('’', "'");
                if let Some(i) = OBJECTIVE_PHRASES
                    .iter()
                    .find_map(|p| lower.find(p).map(|i| i + p.len()))
                {
                    let rest = s[i..].trim();
                    let rest = rest.strip_prefix("to ").unwrap_or(rest);
                    if !rest.is_empty() {
                        self.frame.objective = Some(item(rest));
                    }
                }
                if DECISION_PHRASES.iter().any(|p| lower.contains(p)) {
                    self.add_decision(None, item(s), false);
                }
                if from_agent && PROMISE_PHRASES.iter().any(|p| lower.contains(p)) {
                    self.add_promise(item(s));
                }
                if from_agent && NEXT_PREFIXES.iter().any(|p| lower.starts_with(p)) {
                    self.frame.next_action = Some(item(s));
                }
            }
        }
    }

    fn apply(&mut self, label: Label, topic: Option<String>, value: &str) {
        let f = &mut self.frame;
        match label {
            Label::Objective => f.objective = Some(item(value)),
            Label::LatestRequest => f.latest_request = Some(item(value)),
            Label::Verified => f.last_verified_state = Some(item(value)),
            Label::Decision { supersede } => {
                let (decision, supersedes) = split_supersedes(value);
                if let Some(old) = supersedes {
                    f.decisions.push(WorkDecision {
                        topic,
                        decision: item(decision),
                        supersedes: Some(clip(old, FRAME_SUPERSEDES_CHARS)),
                    });
                } else {
                    self.add_decision(topic, item(decision), supersede);
                }
            }
            Label::Question => {
                let q = item(value);
                if !f
                    .unresolved_questions
                    .iter()
                    .any(|x| normalized(x) == normalized(&q))
                {
                    f.unresolved_questions.push(q);
                }
            }
            Label::Answered => {
                f.unresolved_questions.retain(|q| !refers_to(value, q));
                if f.awaiting_reply
                    .as_deref()
                    .is_some_and(|q| refers_to(value, q))
                {
                    f.awaiting_reply = None;
                }
            }
            Label::AwaitingReply => f.awaiting_reply = Some(item(value)),
            Label::Promise => self.add_promise(item(value)),
            Label::PromiseKept => f.promises.retain(|p| !refers_to(value, p)),
            Label::Job => self.add_job(item(value)),
            Label::JobDone => {
                let key = job_key(value);
                f.active_jobs
                    .retain(|j| job_key(j) != key && !refers_to(value, j));
            }
            Label::Next => f.next_action = Some(item(value)),
        }
    }

    /// Adds a decision. One on a topic that already has a decision replaces it; a superseding
    /// decision with no topic replaces the most recent decision and takes its topic.
    fn add_decision(&mut self, topic: Option<String>, decision: String, supersede: bool) {
        let decisions = &mut self.frame.decisions;
        if decisions
            .iter()
            .any(|d| normalized(&d.decision) == normalized(&decision) && d.topic == topic)
        {
            return;
        }
        let same_topic = |d: &WorkDecision| match (&d.topic, &topic) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        };
        let replaced = match decisions.iter().rposition(same_topic) {
            Some(i) => Some(decisions.remove(i)),
            None if supersede && topic.is_none() => decisions.pop(),
            None => None,
        };
        let topic = topic.or_else(|| replaced.as_ref().and_then(|d| d.topic.clone()));
        decisions.push(WorkDecision {
            topic,
            supersedes: replaced.map(|d| clip(&d.decision, FRAME_SUPERSEDES_CHARS)),
            decision,
        });
    }

    fn add_promise(&mut self, promise: String) {
        if !self
            .frame
            .promises
            .iter()
            .any(|p| normalized(p) == normalized(&promise))
        {
            self.frame.promises.push(promise);
        }
    }

    fn add_job(&mut self, job: String) {
        let key = job_key(&job);
        if !self.frame.active_jobs.iter().any(|j| job_key(j) == key) {
            self.frame.active_jobs.push(job);
        }
    }

    fn observe_result(&mut self, tool_use_id: &str, content: &str, is_error: bool) {
        let (name, input) = self
            .calls
            .get(tool_use_id)
            .cloned()
            .unwrap_or_else(|| ("tool".to_string(), Value::Null));
        self.frame.last_verified_state = Some(result_digest(&name, content, is_error));
        if is_error {
            return;
        }
        let out: Value = serde_json::from_str(content).unwrap_or(Value::Null);
        let field = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        match name.as_str() {
            "shell" if input.get("background").and_then(Value::as_bool) == Some(true) => {
                if let Some(id) = field(&out, "job_id") {
                    let command = field(&input, "command").unwrap_or_default();
                    self.add_job(item(&format!("{id} (shell: {})", clip(&command, 80))));
                }
            }
            "subagent_spawn" => {
                if let Some(id) = field(&out, "id") {
                    let task = field(&input, "task").unwrap_or_default();
                    self.add_job(item(&format!("{id} (subagent: {})", clip(&task, 80))));
                }
            }
            "job_status" | "job_kill" => {
                let done = matches!(
                    field(&out, "status").as_deref(),
                    Some("exited" | "dead" | "killed")
                );
                if let Some(id) = field(&out, "job_id").or_else(|| field(&input, "job_id"))
                    && done
                {
                    self.finish_job(&id);
                }
            }
            "subagent_status" => {
                let done = matches!(
                    field(&out, "status").as_deref(),
                    Some("completed" | "failed" | "budget_exceeded" | "timed_out" | "cancelled")
                );
                if let Some(id) = field(&input, "id")
                    && done
                {
                    self.finish_job(&id);
                }
            }
            "subagent_cancel" if out.get("cancelled").and_then(Value::as_bool) == Some(true) => {
                if let Some(id) = field(&input, "id") {
                    self.finish_job(&id);
                }
            }
            _ => {}
        }
    }

    fn finish_job(&mut self, id: &str) {
        let key = id.to_ascii_lowercase();
        self.frame.active_jobs.retain(|j| job_key(j) != key);
    }

    fn finish(mut self) -> ActiveWorkFrame {
        fn keep_newest<T>(v: &mut Vec<T>, max: usize) {
            let extra = v.len().saturating_sub(max);
            v.drain(..extra);
        }
        let f = &mut self.frame;
        keep_newest(&mut f.decisions, MAX_DECISIONS);
        keep_newest(&mut f.unresolved_questions, MAX_QUESTIONS);
        keep_newest(&mut f.promises, MAX_PROMISES);
        keep_newest(&mut f.active_jobs, MAX_JOBS);
        if f.latest_request.is_some() && f.latest_request == f.objective {
            f.latest_request = None;
        }
        self.frame
    }
}

/// `"use X (replaces: use Y)"` -> `("use X", Some("use Y"))`.
fn split_supersedes(value: &str) -> (&str, Option<&str>) {
    match value.rfind(" (replaces: ") {
        Some(i) if value.ends_with(')') => (
            value[..i].trim(),
            Some(value[i + " (replaces: ".len()..value.len() - 1].trim()),
        ),
        _ => (value, None),
    }
}

/// The work frame as of the end of `messages`: earlier summary frames carried forward, then
/// everything said and done after them.
pub fn active_work_frame(messages: &[Message]) -> ActiveWorkFrame {
    let mut builder = FrameBuilder::default();
    for m in messages {
        builder.observe(m);
    }
    builder.finish()
}

impl ActiveWorkFrame {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The frame as a delimited block of labeled lines, at most `max_bytes` long. When it does
    /// not fit, the least orienting lines go first: the verified state, open questions, the
    /// latest request, then the oldest decisions, jobs and promises; the objective and next
    /// action go last. Empty when there is nothing to carry.
    pub fn render(&self, max_bytes: usize) -> String {
        // (keep priority, reading position, line); lower priority values are kept first.
        let mut lines: Vec<(usize, usize, String)> = Vec::new();
        let mut push = |priority: usize, line: String| {
            let position = lines.len();
            lines.push((priority, position, line));
        };
        if let Some(o) = &self.objective {
            push(0, format!("Objective: {o}"));
        }
        if let Some(r) = &self.latest_request {
            push(60, format!("Latest request: {r}"));
        }
        if let Some(v) = &self.last_verified_state {
            push(80, format!("Last verified state: {v}"));
        }
        let n = self.decisions.len();
        for (i, d) in self.decisions.iter().enumerate() {
            let mut line = match &d.topic {
                Some(t) => format!("Decision ({t}): {}", d.decision),
                None => format!("Decision: {}", d.decision),
            };
            if let Some(old) = &d.supersedes {
                line.push_str(&format!(" (replaces: {old})"));
            }
            push(40 + (n - i), line);
        }
        let n = self.unresolved_questions.len();
        for (i, q) in self.unresolved_questions.iter().enumerate() {
            push(70 + (n - i), format!("Unresolved question: {q}"));
        }
        if let Some(q) = &self.awaiting_reply {
            push(20, format!("Awaiting reply: {q}"));
        }
        let n = self.promises.len();
        for (i, p) in self.promises.iter().enumerate() {
            push(10 + (n - i), format!("Promise: {p}"));
        }
        let n = self.active_jobs.len();
        for (i, j) in self.active_jobs.iter().enumerate() {
            push(30 + (n - i), format!("Active job: {j}"));
        }
        if let Some(a) = &self.next_action {
            push(1, format!("Next action: {a}"));
        }
        if lines.is_empty() {
            return String::new();
        }
        let mut budget =
            max_bytes.saturating_sub(WORK_FRAME_START.len() + WORK_FRAME_END.len() + 2);
        let mut by_priority: Vec<&(usize, usize, String)> = lines.iter().collect();
        by_priority.sort_by_key(|(priority, position, _)| (*priority, *position));
        let mut kept: Vec<&(usize, usize, String)> = Vec::new();
        for entry in by_priority {
            let cost = entry.2.len() + 1;
            if cost <= budget {
                budget -= cost;
                kept.push(entry);
            }
        }
        if kept.is_empty() {
            return String::new();
        }
        kept.sort_by_key(|(_, position, _)| *position);
        let mut out = String::from(WORK_FRAME_START);
        for (_, _, line) in kept {
            out.push('\n');
            out.push_str(line);
        }
        out.push('\n');
        out.push_str(WORK_FRAME_END);
        out
    }

    /// The last frame section in `text`, if it has one.
    pub fn parse(text: &str) -> Option<Self> {
        let start = text.rfind(WORK_FRAME_START)? + WORK_FRAME_START.len();
        let body = &text[start..];
        let body = body.find(WORK_FRAME_END).map_or(body, |end| &body[..end]);
        let mut f = Self::default();
        for line in body.lines() {
            let Some((label, topic, value)) = parse_labeled(line) else {
                continue;
            };
            match label {
                Label::Objective => f.objective = Some(value),
                Label::LatestRequest => f.latest_request = Some(value),
                Label::Verified => f.last_verified_state = Some(value),
                Label::Decision { .. } => {
                    let (decision, supersedes) = split_supersedes(&value);
                    f.decisions.push(WorkDecision {
                        topic,
                        decision: decision.to_string(),
                        supersedes: supersedes.map(str::to_string),
                    });
                }
                Label::Question => f.unresolved_questions.push(value),
                Label::AwaitingReply => f.awaiting_reply = Some(value),
                Label::Promise => f.promises.push(value),
                Label::Job => f.active_jobs.push(value),
                Label::Next => f.next_action = Some(value),
                Label::Answered | Label::PromiseKept | Label::JobDone => {}
            }
        }
        Some(f)
    }
}

/// `text` with both frame markers made inert, so text that quotes them can neither open nor
/// close a frame section. Nothing else changes.
pub(crate) fn defuse_work_frame_markers(text: &str) -> String {
    text.replace(WORK_FRAME_START, DEFUSED_START)
        .replace(WORK_FRAME_END, DEFUSED_END)
}

/// `text` without any frame section (and the line break before each). A marker left over (a
/// start with no end after it, or an end with no start before it) is only defused, so text that
/// follows a stray marker is never lost and no live marker remains.
pub fn strip_work_frames(text: &str) -> Cow<'_, str> {
    if !text.contains(WORK_FRAME_START) && !text.contains(WORK_FRAME_END) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(WORK_FRAME_START) {
        match rest[i..].find(WORK_FRAME_END) {
            Some(end) => {
                out.push_str(rest[..i].strip_suffix('\n').unwrap_or(&rest[..i]));
                rest = &rest[i + end + WORK_FRAME_END.len()..];
            }
            None => {
                out.push_str(&rest[..i]);
                out.push_str(DEFUSED_START);
                rest = &rest[i + WORK_FRAME_START.len()..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out.replace(WORK_FRAME_END, DEFUSED_END))
}
