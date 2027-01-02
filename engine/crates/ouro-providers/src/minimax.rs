//! What MiniMax needs beside the shared chat adapter ([`crate::chat`]), each learned on the v1
//! engine (`src/heart/providers/minimax.ts`, `src/heart/printed-tool-calls.ts`):
//!
//! - Its thinking can come as `<think>` text inside the answer. Here it is always thinking.
//! - It plans between tool calls and works its plan out again unless each step's thinking goes back
//!   with that step (<https://platform.minimax.io/docs/guides/text-m2-function-call>).
//! - It sometimes writes a tool call out as text instead of making it (ourostack/ouroboros#3770).
//!   Nobody is shown that text, and [`StopReason::WroteCall`] has the turn ask again.
//! - It can say that a request failed in `base_resp`, on an HTTP 200.

use crate::chat::ChatDecoder;
use crate::sse::SseEvent;
use crate::wire::{Decoder, map_stream_error};
use ouro_core::exec::{Effort, ModelError, ModelEvent, ModelRequest, StopReason, Usage};
use ouro_core::message::ContentBlock;
use serde_json::{Value, json};
use std::collections::HashMap;

/// Whose thinking a [`ContentBlock::Thinking`] is. Only MiniMax gets it back.
const PROVIDER: &str = "minimax";

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// MiniMax's own marks around a call. Wherever one stands, a call was written out.
const CALL_MARKS: [&str; 2] = ["]<]minimax[>[", "<minimax:tool_call>"];

/// The same call without a mark, which an answer may also just talk about: see [`bare_call`].
const BARE_CALL: &str = "<invoke name=";
const IN_A_CALL: [&str; 3] = ["<parameter", "</invoke>", "{"];

/// The models that take a `reasoning_effort`, each every level of [`Effort`]; left out, they think at
/// `max` (<https://platform.minimax.io/docs/guides/text-models-matrix.md>, read 2027-01-02). Whole
/// names, since MiniMax may refuse a field that a later model doesn't take.
const TAKE_EFFORT: [&str; 3] = ["minimax-m4", "minimax-m4-highspeed", "minimax-m3.1-flash"];

/// The `reasoning_effort` a request for `model` carries when it is `asked` for. `None` when it
/// carries none.
pub(crate) fn effort(asked: Effort, model: &str) -> Option<&'static str> {
    let id = model.to_ascii_lowercase();
    let id = id.rsplit('/').next().unwrap_or(&id);
    TAKE_EFFORT.contains(&id).then(|| asked.as_str())
}

/// Asks for the thinking in a field of its own, and gives back the thinking `request` holds, each
/// with the calls it led to. The turn has already left out what earlier turns thought.
pub(crate) fn add_thinking(request: &ModelRequest, body: &mut Value) {
    // No longer in MiniMax's docs on 2026-12-31, which say thinking is always apart. Without it,
    // half of MiniMax-M3's replies that day had it in the answer.
    body["reasoning_split"] = json!(true);
    let mut thinking = HashMap::new();
    for message in request.sendable().messages {
        let thought: String = (message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Thinking {
                    provider, thinking, ..
                } if provider == PROVIDER => Some(thinking.as_str()),
                _ => None,
            })
            .collect();
        if let Some((call, ..)) = message.tool_uses().first()
            && !thought.is_empty()
        {
            thinking.insert(call.to_string(), thought);
        }
    }
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        let call = message["tool_calls"][0]["id"].as_str();
        if let Some(thought) = call.and_then(|call| thinking.remove(call)) {
            message["reasoning_content"] = json!(thought);
        }
    }
}

/// The failure `reply` reports in `base_resp`, whatever its HTTP status was
/// (<https://platform.minimax.io/docs/api-reference/errorcode>).
fn failure(reply: &Value) -> Option<ModelError> {
    let base = &reply["base_resp"];
    let code = base["status_code"].as_i64().filter(|code| *code != 0)?;
    let words = base["status_msg"].as_str().unwrap_or_default();
    let why = format!("MiniMax refused the request: {words} ({code})");
    Some(match code {
        1008 | 2053 | 2056 | 2067 => ModelError::QuotaExhausted(why),
        1004 | 2049 => ModelError::SignInRefused {
            provider: None,
            why,
        },
        1002 | 1039 | 1041 | 1045 | 2045..=2047 | 2062 => ModelError::RateLimited {
            retry_after_ms: None,
        },
        1000 | 1001 | 1013 | 1024 | 1033 | 2064 | 2066 => ModelError::Unavailable(why),
        _ => map_stream_error("invalid_request_error", &why),
    })
}

/// `line` without its indent and the mark of a list item, which can hold a code block of its own.
fn past_list_mark(line: &str) -> &str {
    let line = line.trim_start();
    let item = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let marks: &[&str] = if item.len() == line.len() {
        &["- ", "* ", "+ "]
    } else {
        &[". ", ") "]
    };
    (marks.iter())
        .find_map(|mark| item.strip_prefix(mark))
        .map_or(line, str::trim_start)
}

/// Whether what follows `text` is inside a Markdown code block or inline code.
fn ends_in_code(text: &str) -> bool {
    let (lines, last) = text.rsplit_once('\n').unwrap_or(("", text));
    let mut fence: Option<&str> = None;
    for line in lines.lines().map(past_list_mark) {
        let Some(mark) = line.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            continue;
        };
        let rest = line.trim_start_matches(mark);
        let run = &line[..line.len() - rest.len()];
        match fence {
            _ if run.len() < 3 => {}
            None if mark == '`' && rest.contains('`') => {}
            None => fence = Some(run),
            Some(open) if run.starts_with(open) && rest.trim().is_empty() => fence = None,
            Some(_) => {}
        }
    }
    let mut inline = 0;
    for run in last.split(|c| c != '`').filter(|run| !run.is_empty()) {
        inline = match inline {
            0 => run.len(),
            open if open == run.len() => 0,
            open => open,
        };
    }
    fence.is_some() || inline > 0
}

/// Whether the [`OPEN`] that follows `text` is shown as code. Inline, only right after its backtick:
/// a stray one earlier in the line must not turn thinking into words.
fn shown_as_code(text: &str) -> bool {
    let line = text.rfind('\n').map_or(0, |at| at + 1);
    ends_in_code(&text[..line]) || (text.ends_with('`') && ends_in_code(text))
}

/// Where [`OPEN`] stands in `text` as a tag, after what the reader has of the reply.
fn thinking_at(shown: &str, text: &str) -> Option<usize> {
    (text.match_indices(OPEN).map(|(at, _)| at))
        .find(|at| !shown_as_code(&format!("{shown}{}", &text[..*at])))
}

/// `words` without the thinking written into them.
fn without_thinking(words: &str) -> String {
    let (mut said, mut rest) = (String::new(), words);
    while let Some(open) = thinking_at(&said, rest) {
        said.push_str(&rest[..open]);
        let thought = &rest[open + OPEN.len()..];
        rest = (thought.find(CLOSE)).map_or("", |close| &thought[close + CLOSE.len()..]);
    }
    let left = said + rest;
    if left.len() == words.len() {
        left
    } else {
        left.trim().to_string()
    }
}

/// Whether the [`BARE_CALL`] at `at` in `text` is a call: it starts its line, or a parameter or
/// its end follows. `None` while what follows it hasn't arrived.
fn bare_call(text: &str, at: usize) -> Option<bool> {
    let line = text[..at].rsplit('\n').next().unwrap_or_default();
    if line.trim().is_empty() {
        return Some(true);
    }
    let after = &text[at + BARE_CALL.len()..];
    let end = after.find(['>', '\n'])?;
    let Some(inside) = after[end..].strip_prefix('>').map(str::trim_start) else {
        return Some(false);
    };
    if IN_A_CALL.iter().any(|tag| inside.starts_with(tag)) {
        return Some(true);
    }
    let undecided = IN_A_CALL.iter().any(|tag| tag.starts_with(inside));
    (!undecided).then_some(false)
}

/// Where in `text` a written-out call starts, after what the reader has of the reply.
fn call_at(shown: &str, text: &str) -> Option<usize> {
    let marked = CALL_MARKS.iter().filter_map(|mark| text.find(mark));
    let bare = text.match_indices(BARE_CALL).map(|(at, _)| at).find(|at| {
        let (whole, at) = (format!("{shown}{text}"), shown.len() + at);
        bare_call(&whole, at) == Some(true) && !ends_in_code(&whole[..at])
    });
    marked.chain(bare).min()
}

/// How much of the end of `text`, after what the reader has, may be the start of a tag or a call,
/// so it waits for the rest.
fn unsure(shown: &str, text: &str) -> usize {
    let begun = [OPEN, CALL_MARKS[0], CALL_MARKS[1], BARE_CALL]
        .iter()
        .map(|tag| begins(text, tag))
        .max();
    let undecided = (text.match_indices(BARE_CALL))
        .find(|(at, _)| bare_call(&format!("{shown}{text}"), shown.len() + at).is_none())
        .map(|(at, _)| text.len() - at);
    begun.max(undecided).unwrap_or_default()
}

/// Whether a reply that ends in `tail` stopped inside a call: after its whole first tag, or once one
/// of MiniMax's own marks has its name in it.
fn begun_call(tail: &str) -> bool {
    (tail.starts_with(BARE_CALL) && tail.contains('>'))
        || (tail.contains("minimax") && CALL_MARKS.iter().any(|mark| mark.starts_with(tail)))
}

/// How many bytes at the end of `text` are the start of `tag`, but not all of it.
fn begins(text: &str, tag: &str) -> usize {
    (1..tag.len())
        .rev()
        .find(|len| text.ends_with(&tag[..*len]))
        .unwrap_or_default()
}

/// The words in `call` that would reach a person. Any other tool may well be given text about
/// thinking or a call.
fn words_for_a_person(call: &mut ContentBlock) -> Vec<&mut Value> {
    let ContentBlock::ToolUse { name, input, .. } = call else {
        return Vec::new();
    };
    match name.as_str() {
        "send_message" if input.is_string() => vec![input],
        "send_message" => (input.as_object_mut().into_iter())
            .flat_map(|args| args.values_mut())
            .collect(),
        "rest" => input.get_mut("hang_up").into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Takes thinking out of the words `call` has for a person, and says whether they carry a
/// written-out call.
fn says_a_call(call: &mut ContentBlock) -> bool {
    let mut carries = false;
    for said in words_for_a_person(call) {
        let Some(words) = said.as_str().map(without_thinking) else {
            continue;
        };
        carries |= call_at("", &words).is_some();
        *said = Value::String(words);
    }
    carries
}

/// Reads MiniMax's stream with [`ChatDecoder`], then sorts its text into words, thinking and calls
/// it wrote out.
#[derive(Default)]
pub(crate) struct MiniMaxDecoder {
    chat: ChatDecoder,
    /// Text not sorted yet: its end may be the start of a tag.
    held: String,
    /// The words the reader has.
    shown: String,
    thinking: String,
    in_thinking: bool,
    /// Whether it began to write a call out. All text from there on is dropped.
    wrote_call: bool,
    /// Its real calls, until the whole reply is known.
    calls: Vec<ContentBlock>,
}

impl MiniMaxDecoder {
    pub(crate) fn reporting(report: ouro_core::CallReport) -> Self {
        Self {
            chat: ChatDecoder::reporting(report),
            ..Default::default()
        }
    }

    fn sort(&mut self, events: Vec<ModelEvent>) -> Vec<ModelEvent> {
        let mut out = Vec::new();
        for event in events {
            match event {
                ModelEvent::TextDelta(text) => {
                    self.held.push_str(&text);
                    self.read_held(false, &mut out);
                }
                ModelEvent::ThinkingDelta(text) => self.think(text, &mut out),
                ModelEvent::Block(call) => self.calls.push(call),
                ModelEvent::Stop(stop) => self.end(stop, &mut out),
                usage @ ModelEvent::Usage(_) => out.push(usage),
            }
        }
        out
    }

    fn think(&mut self, text: String, out: &mut Vec<ModelEvent>) {
        if !text.is_empty() {
            self.thinking.push_str(&text);
            out.push(ModelEvent::ThinkingDelta(text));
        }
    }

    /// Takes the first `len` bytes of the held text.
    fn take(&mut self, len: usize) -> String {
        self.held.drain(..len).collect()
    }

    fn say(&mut self, len: usize, out: &mut Vec<ModelEvent>) {
        let text = self.take(len);
        if !text.is_empty() {
            self.shown.push_str(&text);
            out.push(ModelEvent::TextDelta(text));
        }
    }

    fn read_held(&mut self, ended: bool, out: &mut Vec<ModelEvent>) {
        while !self.wrote_call {
            if self.in_thinking {
                let close = self.held.find(CLOSE);
                let unsure = if ended { 0 } else { begins(&self.held, CLOSE) };
                let thought = self.take(close.unwrap_or(self.held.len() - unsure));
                self.think(thought, out);
                if close.is_none() {
                    return;
                }
                self.take(CLOSE.len());
                self.in_thinking = false;
                continue;
            }
            let open = thinking_at(&self.shown, &self.held);
            match (call_at(&self.shown, &self.held), open) {
                (Some(call), open) if open.is_none_or(|open| call < open) => {
                    self.say(call, out);
                    self.wrote_call = true;
                }
                (_, Some(open)) => {
                    self.say(open, out);
                    self.take(OPEN.len());
                    self.in_thinking = true;
                }
                _ => {
                    let left = unsure(&self.shown, &self.held);
                    // At the end, a call that never got past its first tag is still one.
                    if ended && !begun_call(&self.held[self.held.len() - left..]) {
                        self.say(self.held.len(), out);
                        return;
                    }
                    self.say(self.held.len() - left, out);
                    if !ended {
                        return;
                    }
                    self.wrote_call = true;
                }
            }
        }
        self.held.clear();
    }

    fn end(&mut self, stop: StopReason, out: &mut Vec<ModelEvent>) {
        self.read_held(true, out);
        if !self.thinking.is_empty() {
            out.push(ModelEvent::Block(ContentBlock::Thinking {
                provider: PROVIDER.into(),
                thinking: std::mem::take(&mut self.thinking),
                signature: None,
            }));
        }
        let mut calls = std::mem::take(&mut self.calls);
        let mut said = false;
        for call in &mut calls {
            said |= says_a_call(call);
        }
        // Beside a real call the text is only cut: that call still counts.
        if self.wrote_call && calls.is_empty() || said {
            out.push(ModelEvent::Stop(StopReason::WroteCall));
            return;
        }
        out.extend(calls.into_iter().map(ModelEvent::Block));
        out.push(ModelEvent::Stop(stop));
    }
}

impl Decoder for MiniMaxDecoder {
    fn on_json(&self, reply: &Value) {
        self.chat.on_json(reply);
    }

    fn on_event(&mut self, event: &SseEvent) -> Result<Vec<ModelEvent>, ModelError> {
        if event.data.contains("base_resp")
            && let Some(error) = serde_json::from_str(&event.data)
                .ok()
                .as_ref()
                .and_then(failure)
        {
            return Err(error);
        }
        let events = self.chat.on_event(event)?;
        Ok(self.sort(events))
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        let events = self.chat.on_eof()?;
        Ok(self.sort(events))
    }

    fn began_call(&self) -> bool {
        self.chat.began_call()
    }

    fn refusing(&self) -> Option<ModelError> {
        self.chat.refusing()
    }

    fn done(&self) -> bool {
        self.chat.done()
    }

    fn interrupted_usage(&mut self) -> Usage {
        self.chat.interrupted_usage()
    }

    fn json_failure(&self, reply: &Value) -> Option<ModelError> {
        failure(reply)
    }
}
