//! What `ouro-v2 chat` draws in a terminal and how it reads keys there: the line under each
//! turn, tool progress lines, the spinner, a key decoder and line editor (history, Tab
//! completion, bracketed paste), and raw mode through `stty`, put back on exit and on panic.
//!
//! Everything here but [`RawTerminal`] is pure, so the chat's tests drive it with bytes.

use super::tokens;
use serde_json::Value;
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

/// ANSI styling, on only for a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Paint(pub(super) bool);

impl Paint {
    fn wrap(self, code: &str, text: &str) -> String {
        if self.0 && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub(super) fn dim(self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub(super) fn bold(self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub(super) fn green(self, text: &str) -> String {
        self.wrap("32", text)
    }

    pub(super) fn red(self, text: &str) -> String {
        self.wrap("31", text)
    }

    pub(super) fn yellow(self, text: &str) -> String {
        self.wrap("33", text)
    }

    pub(super) fn accent(self, text: &str) -> String {
        self.wrap("1;36", text)
    }

    /// A tool line with its leading glyph in its color and the rest quiet; a failure stays
    /// readable.
    pub(super) fn tool_line(self, line: &str) -> String {
        let body = line.trim_start();
        let indent = &line[..line.len() - body.len()];
        let mut chars = body.chars();
        let Some(glyph) = chars.next() else {
            return line.to_string();
        };
        let rest = chars.as_str();
        let g = glyph.to_string();
        let (glyph, rest) = match glyph {
            '✓' => (self.green(&g), self.dim(rest)),
            '✗' => (self.red(&g), rest.to_string()),
            '⏸' | '⏹' => (self.yellow(&g), rest.to_string()),
            _ => (self.accent(&g), self.dim(rest)),
        };
        format!("{indent}{glyph}{rest}")
    }
}

/// Text with its ANSI escape sequences removed: what a person reads.
#[cfg(test)]
pub(super) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for f in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&f) {
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// `12ms`, `1.2s`, `14s`, `2m 05s`.
pub(super) fn elapsed(d: Duration) -> String {
    let ms = d.as_millis();
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..10_000 => format!("{:.1}s", d.as_secs_f64()),
        10_000..60_000 => format!("{}s", ms / 1_000),
        _ => format!("{}m {:02}s", ms / 60_000, (ms / 1_000) % 60),
    }
}

/// What one turn (or a whole chat) cost in tokens, as a turn report counts them: `input`
/// excludes what the provider read from or wrote to its prompt cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TurnUsage {
    pub(super) input: u64,
    pub(super) output: u64,
    pub(super) cache_read: u64,
    pub(super) cache_write: u64,
}

impl TurnUsage {
    /// The `usage` block of a turn report, if it has one.
    pub(super) fn of(report: &Value) -> Option<Self> {
        let usage = report.get("usage").filter(|u| u.is_object())?;
        let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        Some(Self {
            input: n("input_tokens"),
            output: n("output_tokens"),
            cache_read: n("cache_read_tokens"),
            cache_write: n("cache_write_tokens"),
        })
    }

    /// Every token the prompts carried: fresh input and what was read from or written to the
    /// cache.
    pub(super) fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    pub(super) fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.prompt() == 0 && self.output == 0
    }

    /// `1.1k of 1.4k input tokens from cache (79%)`.
    pub(super) fn cache_share(&self) -> String {
        let prompt = self.prompt();
        let share = (self.cache_read * 100).checked_div(prompt).unwrap_or(0);
        format!(
            "{} of {} input tokens from cache ({share}%)",
            tokens(self.cache_read as usize),
            tokens(prompt as usize)
        )
    }
}

/// The line under a turn: `tokens: 1.4k in (1.1k cached) · 210 out · 1.2s`.
pub(super) fn footer(usage: Option<TurnUsage>, steps: u64, took: Duration) -> String {
    let mut parts = Vec::new();
    if let Some(u) = usage.filter(|u| !u.is_empty()) {
        let mut cache = Vec::new();
        if u.cache_read > 0 {
            cache.push(format!("{} cached", tokens(u.cache_read as usize)));
        }
        if u.cache_write > 0 {
            cache.push(format!(
                "{} written to cache",
                tokens(u.cache_write as usize)
            ));
        }
        let cache = if cache.is_empty() {
            String::new()
        } else {
            format!(" ({})", cache.join(", "))
        };
        parts.push(format!("tokens: {} in{cache}", tokens(u.prompt() as usize)));
        parts.push(format!("{} out", tokens(u.output as usize)));
    }
    if steps > 1 {
        parts.push(format!("{steps} steps"));
    }
    parts.push(elapsed(took));
    parts.join(" · ")
}

/// Whitespace runs, newlines included, folded to single spaces.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `max` characters, the last an ellipsis when it was cut.
pub(super) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The argument that says most about a tool call: its path, command, query or URL, else its
/// first text argument, else its JSON, on one line and clipped.
pub(super) fn tool_args(input: &Value) -> String {
    const TELLING: [&str; 11] = [
        "path",
        "file_path",
        "file",
        "command",
        "cmd",
        "query",
        "pattern",
        "url",
        "name",
        "id",
        "message",
    ];
    let text = match input {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Object(map) => TELLING
            .iter()
            .find_map(|k| map.get(*k).and_then(Value::as_str))
            .or_else(|| map.values().find_map(Value::as_str))
            .map_or_else(|| input.to_string(), str::to_string),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    clip(&one_line(&text), 60)
}

/// `read_file src/lib.rs`: a tool call by its name and its most telling argument.
pub(super) fn tool_label(name: &str, input: &Value) -> String {
    let args = tool_args(&ouro_core::deed(name, input));
    if args.is_empty() {
        name.to_string()
    } else {
        format!("{name} {args}")
    }
}

/// `▸ read_file src/lib.rs`: a call the model asked for, before it runs.
pub(super) fn tool_started(name: &str, input: &Value) -> String {
    format!("▸ {}", tool_label(name, input))
}

/// How a tool call ended, as far as the chat can see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolEnd {
    Ok,
    /// The tool's error, first line.
    Failed(String),
    /// The turn paused on it for an approval.
    Waiting,
    /// The turn stopped before its result came back.
    Stopped,
}

/// `✓ read_file src/lib.rs (12ms)`, `✗ shell cargo test: exit 1 (40ms)`, `⏸ wire_money waits
/// for your approval`; `label` is the call as [`tool_label`] names it.
pub(super) fn tool_finished(label: &str, end: &ToolEnd, took: Option<Duration>) -> String {
    let took = took
        .map(|d| format!(" ({})", elapsed(d)))
        .unwrap_or_default();
    match end {
        ToolEnd::Ok => format!("✓ {label}{took}"),
        ToolEnd::Failed(why) => {
            let why = clip(&one_line(why), 60);
            if why.is_empty() {
                format!("✗ {label}{took}")
            } else {
                format!("✗ {label}: {why}{took}")
            }
        }
        ToolEnd::Waiting => format!("⏸ {label} waits for your approval"),
        ToolEnd::Stopped => format!("⏹ {label} stopped before it finished"),
    }
}

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// `⠹ thinking · 2.4s`: the line shown while the chat waits.
pub(super) fn spinner(frame: usize, label: &str, took: Duration) -> String {
    let took = if took < Duration::from_secs(60) {
        format!("{:.1}s", took.as_secs_f64())
    } else {
        elapsed(took)
    };
    format!("{} {label} · {took}", FRAMES[frame % FRAMES.len()])
}

// ---- Keys ------------------------------------------------------------------------------------

/// One key press, decoded from what a terminal in raw mode sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Key {
    Char(char),
    Enter,
    /// Ctrl-J or Alt-Enter: a new line inside the message.
    Newline,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    CtrlC,
    CtrlD,
    CtrlK,
    CtrlL,
    CtrlU,
    CtrlW,
    Esc,
    PasteStart,
    PasteEnd,
}

/// Turns raw terminal bytes into keys, holding a sequence split across reads until the rest
/// arrives.
#[derive(Debug, Default)]
pub(super) struct KeyDecoder {
    pending: Vec<u8>,
}

enum Decoded {
    /// A key (or bytes that mean nothing here) and how many bytes it took.
    Key(Option<Key>, usize),
    Incomplete,
}

impl KeyDecoder {
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        self.pending.extend_from_slice(bytes);
        let buf = std::mem::take(&mut self.pending);
        let mut keys = Vec::new();
        let mut at = 0;
        while at < buf.len() {
            match decode(&buf[at..]) {
                Decoded::Key(key, used) => {
                    keys.extend(key);
                    at += used.max(1);
                }
                Decoded::Incomplete => break,
            }
        }
        self.pending = buf[at.min(buf.len())..].to_vec();
        keys
    }

    /// The keyboard closed: a lone Esc still waiting is a key of its own.
    pub(super) fn flush(&mut self) -> Vec<Key> {
        let pending = std::mem::take(&mut self.pending);
        if pending == [0x1b] {
            vec![Key::Esc]
        } else {
            Vec::new()
        }
    }
}

fn decode(b: &[u8]) -> Decoded {
    let Some(&first) = b.first() else {
        return Decoded::Incomplete;
    };
    let key = |k: Key| Decoded::Key(Some(k), 1);
    match first {
        0x01 => key(Key::Home),
        0x02 => key(Key::Left),
        0x03 => key(Key::CtrlC),
        0x04 => key(Key::CtrlD),
        0x05 => key(Key::End),
        0x06 => key(Key::Right),
        0x08 | 0x7f => key(Key::Backspace),
        0x09 => key(Key::Tab),
        0x0a => key(Key::Newline),
        0x0b => key(Key::CtrlK),
        0x0c => key(Key::CtrlL),
        0x0d => key(Key::Enter),
        0x0e => key(Key::Down),
        0x10 => key(Key::Up),
        0x15 => key(Key::CtrlU),
        0x17 => key(Key::CtrlW),
        0x1b => escape(b),
        0x00..=0x1f => Decoded::Key(None, 1),
        _ => utf8(b),
    }
}

fn escape(b: &[u8]) -> Decoded {
    let two = |k: Key| Decoded::Key(Some(k), 2);
    match b.get(1) {
        None => Decoded::Incomplete,
        Some(b'[') => csi(b),
        Some(b'O') => match b.get(2) {
            None => Decoded::Incomplete,
            Some(c) => {
                let key = match c {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    _ => None,
                };
                Decoded::Key(key, 3)
            }
        },
        Some(b'b') => two(Key::WordLeft),
        Some(b'f') => two(Key::WordRight),
        Some(0x0d) => two(Key::Newline),
        Some(0x7f) => two(Key::CtrlW),
        Some(_) => Decoded::Key(Some(Key::Esc), 1),
    }
}

/// `ESC [ params final`: arrows, Home/End, Delete, modified arrows and the paste brackets.
fn csi(b: &[u8]) -> Decoded {
    let mut end = 2;
    let fin = loop {
        match b.get(end) {
            None => return Decoded::Incomplete,
            Some(0x20..=0x3f) => end += 1,
            Some(&f @ 0x40..=0x7e) => break f,
            Some(_) => return Decoded::Key(None, end),
        }
    };
    let params = b.get(2..end).unwrap_or_default();
    let modified = params.ends_with(b";5") || params.ends_with(b";3");
    let key = match (params, fin) {
        (b"", b'A') => Some(Key::Up),
        (b"", b'B') => Some(Key::Down),
        (b"", b'C') => Some(Key::Right),
        (b"", b'D') => Some(Key::Left),
        (b"", b'H') | (b"1", b'~') | (b"7", b'~') => Some(Key::Home),
        (b"", b'F') | (b"4", b'~') | (b"8", b'~') => Some(Key::End),
        (b"3", b'~') => Some(Key::Delete),
        (b"200", b'~') => Some(Key::PasteStart),
        (b"201", b'~') => Some(Key::PasteEnd),
        (_, b'C') if modified => Some(Key::WordRight),
        (_, b'D') if modified => Some(Key::WordLeft),
        _ => None,
    };
    Decoded::Key(key, end + 1)
}

fn utf8(b: &[u8]) -> Decoded {
    let Some(&first) = b.first() else {
        return Decoded::Incomplete;
    };
    let len = match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => return Decoded::Key(None, 1),
    };
    let Some(bytes) = b.get(..len) else {
        return Decoded::Incomplete;
    };
    match std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.chars().next())
    {
        Some(c) => Decoded::Key(Some(Key::Char(c)), len),
        None => Decoded::Key(None, 1),
    }
}

// ---- The line editor -------------------------------------------------------------------------

/// What a key did to the line being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Edit {
    /// The line or the cursor changed: draw it again.
    Redraw,
    /// Nothing to draw.
    Nothing,
    /// Enter: the line, taken out of the editor.
    Submit(String),
    /// Ctrl-C; `cleared` when it emptied a line that had text.
    Interrupt { cleared: bool },
    /// Ctrl-D on an empty line.
    Eof,
    /// Ctrl-L.
    ClearScreen,
    /// Tab.
    Complete,
}

/// One line of input with a cursor, the chat's history behind Up and Down, and pastes that
/// keep their new lines.
#[derive(Debug, Default)]
pub(super) struct LineEditor {
    buf: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    /// While Up and Down browse `history`: where, and the line typed before browsing.
    browse: Option<(usize, Vec<char>)>,
    pasting: bool,
}

impl LineEditor {
    pub(super) fn line(&self) -> String {
        self.buf.iter().collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[cfg(test)]
    pub(super) fn history(&self) -> &[String] {
        &self.history
    }

    /// Remembers `line` for Up, unless it is blank or repeats the last one.
    pub(super) fn remember(&mut self, line: &str) {
        if !line.trim().is_empty() && self.history.last().map(String::as_str) != Some(line) {
            self.history.push(line.to_string());
        }
    }

    fn set(&mut self, text: &str) {
        self.buf = text.chars().collect();
        self.cursor = self.buf.len();
    }

    fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
    }

    fn word_start(&self) -> usize {
        let mut at = self.cursor;
        while at > 0 && self.buf.get(at - 1).is_some_and(|c| c.is_whitespace()) {
            at -= 1;
        }
        while at > 0 && self.buf.get(at - 1).is_some_and(|c| !c.is_whitespace()) {
            at -= 1;
        }
        at
    }

    fn word_end(&self) -> usize {
        let mut at = self.cursor;
        while at < self.buf.len() && self.buf.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        while at < self.buf.len() && self.buf.get(at).is_some_and(|c| !c.is_whitespace()) {
            at += 1;
        }
        at
    }

    pub(super) fn apply(&mut self, key: Key) -> Edit {
        if self.pasting {
            match key {
                Key::PasteEnd => {
                    self.pasting = false;
                    return Edit::Redraw;
                }
                Key::Enter | Key::Newline => self.insert('\n'),
                Key::Tab => self.insert(' '),
                Key::Char(c) => self.insert(c),
                _ => {}
            }
            return Edit::Nothing;
        }
        match key {
            Key::Char(c) => {
                self.insert(c);
                Edit::Redraw
            }
            Key::Enter => {
                let line = self.line();
                self.buf.clear();
                self.cursor = 0;
                self.browse = None;
                self.remember(&line);
                Edit::Submit(line)
            }
            Key::Newline => {
                self.insert('\n');
                Edit::Redraw
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.buf.remove(self.cursor);
                Edit::Redraw
            }
            Key::Delete | Key::CtrlD if self.cursor < self.buf.len() => {
                self.buf.remove(self.cursor);
                Edit::Redraw
            }
            Key::CtrlD if self.buf.is_empty() => Edit::Eof,
            Key::Left if self.cursor > 0 => {
                self.cursor -= 1;
                Edit::Redraw
            }
            Key::Right if self.cursor < self.buf.len() => {
                self.cursor += 1;
                Edit::Redraw
            }
            Key::Home => {
                self.cursor = 0;
                Edit::Redraw
            }
            Key::End => {
                self.cursor = self.buf.len();
                Edit::Redraw
            }
            Key::WordLeft => {
                self.cursor = self.word_start();
                Edit::Redraw
            }
            Key::WordRight => {
                self.cursor = self.word_end();
                Edit::Redraw
            }
            Key::Up => self.older(),
            Key::Down => self.newer(),
            Key::CtrlU => {
                self.buf.drain(..self.cursor);
                self.cursor = 0;
                Edit::Redraw
            }
            Key::CtrlK => {
                self.buf.truncate(self.cursor);
                Edit::Redraw
            }
            Key::CtrlW => {
                let start = self.word_start();
                self.buf.drain(start..self.cursor);
                self.cursor = start;
                Edit::Redraw
            }
            Key::CtrlC => {
                let cleared = !self.buf.is_empty();
                self.buf.clear();
                self.cursor = 0;
                self.browse = None;
                Edit::Interrupt { cleared }
            }
            Key::CtrlL => Edit::ClearScreen,
            Key::Tab => Edit::Complete,
            Key::PasteStart => {
                self.pasting = true;
                Edit::Nothing
            }
            _ => Edit::Nothing,
        }
    }

    fn older(&mut self) -> Edit {
        let at = match &self.browse {
            None if self.history.is_empty() => return Edit::Nothing,
            None => {
                self.browse = Some((self.history.len() - 1, self.buf.clone()));
                self.history.len() - 1
            }
            Some((0, _)) => return Edit::Nothing,
            Some((at, _)) => at - 1,
        };
        if let Some((browsing, _)) = self.browse.as_mut() {
            *browsing = at;
        }
        let line = self.history.get(at).cloned().unwrap_or_default();
        self.set(&line);
        Edit::Redraw
    }

    fn newer(&mut self) -> Edit {
        let Some((at, draft)) = self.browse.take() else {
            return Edit::Nothing;
        };
        if let Some(line) = self.history.get(at + 1).cloned() {
            self.browse = Some((at + 1, draft));
            self.set(&line);
        } else {
            self.buf = draft;
            self.cursor = self.buf.len();
        }
        Edit::Redraw
    }

    /// Tab on a slash command being typed: one match fills it in, several fill in what they
    /// share, and when that adds nothing they come back to be listed.
    pub(super) fn complete(&mut self, commands: &[&str]) -> Vec<String> {
        let line = self.line();
        if !line.starts_with('/')
            || line.contains(char::is_whitespace)
            || self.cursor != self.buf.len()
        {
            return Vec::new();
        }
        let matches: Vec<&str> = commands
            .iter()
            .copied()
            .filter(|c| c.starts_with(&line))
            .collect();
        match matches.as_slice() {
            [] => Vec::new(),
            [one] => {
                self.set(&format!("{one} "));
                Vec::new()
            }
            many => {
                let shared = many.iter().skip(1).fold(many[0].to_string(), |acc, c| {
                    acc.chars()
                        .zip(c.chars())
                        .take_while(|(a, b)| a == b)
                        .map(|(a, _)| a)
                        .collect()
                });
                if shared.len() > line.len() {
                    self.set(&shared);
                    Vec::new()
                } else {
                    many.iter().map(|c| (*c).to_string()).collect()
                }
            }
        }
    }

    /// The prompt and as much of the line around the cursor as fits `width` columns, with the
    /// cursor put back where it is. New lines show as `↵`.
    pub(super) fn render(&self, prompt: &str, prompt_cols: usize, width: usize) -> String {
        let room = width.saturating_sub(prompt_cols + 1).max(8);
        let shown: Vec<char> = self
            .buf
            .iter()
            .map(|&c| match c {
                '\n' => '↵',
                c if c.is_control() => ' ',
                c => c,
            })
            .collect();
        let start = (self.cursor + 1).saturating_sub(room);
        let end = (start + room).min(shown.len());
        let visible: String = shown.get(start..end).unwrap_or_default().iter().collect();
        let col = prompt_cols + (self.cursor - start);
        let mut out = format!("\r\x1b[2K{prompt}{visible}\r");
        if col > 0 {
            out.push_str(&format!("\x1b[{col}C"));
        }
        out
    }
}

// ---- Raw mode --------------------------------------------------------------------------------

/// The terminal settings to put back, while raw mode is on.
static RESTORE: Mutex<Option<String>> = Mutex::new(None);
static PANIC_HOOK: OnceLock<()> = OnceLock::new();

/// Runs `stty` on the controlling terminal; its output, or `None` without one.
fn stty(args: &[&str]) -> Option<String> {
    use ouro_core::exec::OutputOnceEnded;
    // GNU's name for the option that says which terminal, and BSD's.
    let on = if cfg!(target_os = "linux") {
        "-F"
    } else {
        "-f"
    };
    let out = Command::new("stty")
        .args([on, "/dev/tty"])
        .args(args)
        .output_once_ended()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Puts the terminal back as raw mode found it, at most once.
fn restore_terminal() {
    let saved = RESTORE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(saved) = saved {
        let _ = stty(&[&saved]);
        if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
            use std::io::Write;
            let _ = tty.write_all(b"\x1b[?2004l");
        }
    }
}

/// The controlling terminal in raw mode (no line buffering, no echo, Ctrl-C as a key) for as
/// long as this lives. Dropping it, or a panic that ends the process, puts the saved settings
/// back.
pub(super) struct RawTerminal(());

impl RawTerminal {
    /// Raw mode through `stty`, or `None` where there is no terminal or no `stty`.
    pub(super) fn enter() -> Option<Self> {
        let saved = stty(&["-g"]).filter(|s| !s.is_empty())?;
        stty(&[
            "-icanon", "-echo", "-isig", "-iexten", "-ixon", "-icrnl", "min", "1", "time", "0",
        ])?;
        *RESTORE.lock().unwrap_or_else(PoisonError::into_inner) = Some(saved);
        PANIC_HOOK.get_or_init(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                // The chat goes on after a turn that panicked.
                if !ouro_core::panics::caught() {
                    restore_terminal();
                }
                previous(info);
            }));
        });
        Some(Self(()))
    }

    /// The keyboard: the terminal itself, read apart from the process's stdin handle.
    pub(super) fn keys(&self) -> Option<std::fs::File> {
        std::fs::File::open("/dev/tty").ok()
    }

    /// The terminal's width in columns.
    pub(super) fn width(&self) -> Option<usize> {
        stty(&["size"])?.split_whitespace().nth(1)?.parse().ok()
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        restore_terminal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durations_and_footers_read_naturally() {
        assert_eq!(elapsed(Duration::from_millis(12)), "12ms");
        assert_eq!(elapsed(Duration::from_millis(1_240)), "1.2s");
        assert_eq!(elapsed(Duration::from_millis(14_900)), "14s");
        assert_eq!(elapsed(Duration::from_secs(125)), "2m 05s");

        let usage = TurnUsage::of(&json!({"usage": {
            "input_tokens": 300, "output_tokens": 210,
            "cache_read_tokens": 1_100, "cache_write_tokens": 0,
        }}))
        .unwrap();
        assert_eq!(usage.prompt(), 1_400);
        assert_eq!(
            footer(Some(usage), 1, Duration::from_millis(1_200)),
            "tokens: 1.4k in (1.1k cached) · 210 out · 1.2s"
        );
        assert_eq!(
            usage.cache_share(),
            "1.1k of 1.4k input tokens from cache (78%)"
        );
        let written = TurnUsage {
            input: 10,
            output: 5,
            cache_read: 0,
            cache_write: 2_000,
        };
        assert_eq!(
            footer(Some(written), 3, Duration::from_millis(40)),
            "tokens: 2k in (2k written to cache) · 5 out · 3 steps · 40ms"
        );
        assert_eq!(
            footer(None, 0, Duration::from_millis(5)),
            "5ms",
            "a report without usage still says how long it took"
        );
        assert_eq!(TurnUsage::of(&json!({"text": "hi"})), None);
        let mut total = TurnUsage::default();
        assert!(total.is_empty());
        total.add(&usage);
        total.add(&written);
        assert_eq!(total.output, 215);
        assert_eq!(
            TurnUsage::default().cache_share(),
            "0 of 0 input tokens from cache (0%)"
        );
    }

    #[test]
    fn tool_lines_name_the_call_and_how_it_ended() {
        assert_eq!(
            tool_started("read_file", &json!({"path": "src/lib.rs", "limit": 20})),
            "▸ read_file src/lib.rs"
        );
        assert_eq!(
            tool_started("shell", &json!({"command": "cargo test\n  -p ouro-cli"})),
            "▸ shell cargo test -p ouro-cli"
        );
        assert_eq!(
            tool_started("wire_money", &json!({"amount": 5})),
            "▸ wire_money {\"amount\":5}"
        );
        assert_eq!(tool_started("clock", &json!({})), "▸ clock");
        assert_eq!(tool_started("clock", &Value::Null), "▸ clock");
        assert_eq!(tool_started("echo", &json!("hi")), "▸ echo hi");
        assert_eq!(tool_started("count", &json!(3)), "▸ count 3");
        assert_eq!(
            tool_started("note", &json!({"body": "x".repeat(80)}))
                .chars()
                .count(),
            "▸ note ".chars().count() + 60
        );
        assert_eq!(
            tool_label("read_file", &json!({"path": "src/lib.rs"})),
            "read_file src/lib.rs"
        );
        let send = json!({"as_said": "Kit asked when.", "conversation_id": "chat-kit"});
        assert_eq!(tool_label("send_message", &send), "send_message chat-kit");
        assert_eq!(
            tool_finished(
                "read_file src/lib.rs",
                &ToolEnd::Ok,
                Some(Duration::from_millis(12))
            ),
            "✓ read_file src/lib.rs (12ms)"
        );
        assert_eq!(
            tool_finished(
                "shell",
                &ToolEnd::Failed("exit 1\nstderr: boom".into()),
                None
            ),
            "✗ shell: exit 1 stderr: boom"
        );
        assert_eq!(
            tool_finished("shell", &ToolEnd::Failed(String::new()), None),
            "✗ shell"
        );
        assert_eq!(
            tool_finished("wire_money", &ToolEnd::Waiting, None),
            "⏸ wire_money waits for your approval"
        );
        assert_eq!(
            tool_finished("grep", &ToolEnd::Stopped, None),
            "⏹ grep stopped before it finished"
        );
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(
            spinner(11, "thinking", Duration::from_millis(2_400)),
            "⠙ thinking · 2.4s"
        );
        assert_eq!(
            spinner(0, "waiting", Duration::from_secs(61)),
            "⠋ waiting · 1m 01s"
        );
    }

    #[test]
    fn paint_is_plain_off_a_terminal_and_strips_back_to_the_text() {
        let off = Paint(false);
        let on = Paint(true);
        assert_eq!(off.bold("x"), "x");
        assert_eq!(on.bold("x"), "\x1b[1mx\x1b[0m");
        assert_eq!(on.dim(""), "", "nothing to style, no codes");
        for line in [
            "  ✓ read_file (12ms)",
            "  ✗ shell exit 1",
            "  ⏸ wire_money waits",
            "  ▸ grep x",
            "",
        ] {
            assert_eq!(strip_ansi(&on.tool_line(line)), line);
            assert_eq!(off.tool_line(line), line);
        }
        assert_eq!(strip_ansi("a\x1b[2K\x1b7b\x1b"), "ab");
        assert_eq!(
            strip_ansi(&format!("{}{}", on.red("r"), on.yellow("y"))),
            "ry"
        );
    }

    #[test]
    fn the_decoder_reads_keys_sequences_and_text_split_across_reads() {
        let mut d = KeyDecoder::default();
        assert_eq!(
            d.feed(b"hi\r\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[3~\x7f\t\x03\x04"),
            vec![
                Key::Char('h'),
                Key::Char('i'),
                Key::Enter,
                Key::Up,
                Key::Down,
                Key::Right,
                Key::Left,
                Key::Home,
                Key::End,
                Key::Delete,
                Key::Backspace,
                Key::Tab,
                Key::CtrlC,
                Key::CtrlD,
            ]
        );
        assert_eq!(
            d.feed(b"\x1b[1;5D\x1b[1;3C\x1bb\x1bf\x1bOA\x1bOH\x1b[1~\x1b[4~\x1b\r\x1b\x7f"),
            vec![
                Key::WordLeft,
                Key::WordRight,
                Key::WordLeft,
                Key::WordRight,
                Key::Up,
                Key::Home,
                Key::Home,
                Key::End,
                Key::Newline,
                Key::CtrlW,
            ]
        );
        // A sequence and a character cut in two by the read come out whole.
        assert_eq!(d.feed(b"\x1b["), vec![]);
        assert_eq!(d.feed(b"200~"), vec![Key::PasteStart]);
        let snow = "é☃".as_bytes();
        assert_eq!(d.feed(&snow[..1]), vec![]);
        assert_eq!(d.feed(&snow[1..3]), vec![Key::Char('é')]);
        assert_eq!(d.feed(&snow[3..]), vec![Key::Char('☃')]);
        assert_eq!(
            d.feed(b"\x0a\x0b\x0c\x15\x17\x01\x05\x02\x06\x10\x0e\x1f\x1b[201~\x1b[9z\x1bOZ"),
            vec![
                Key::Newline,
                Key::CtrlK,
                Key::CtrlL,
                Key::CtrlU,
                Key::CtrlW,
                Key::Home,
                Key::End,
                Key::Left,
                Key::Right,
                Key::Up,
                Key::Down,
                Key::PasteEnd,
            ]
        );
        assert_eq!(d.feed(b"\x1bx"), vec![Key::Esc, Key::Char('x')]);
        assert_eq!(d.feed(b"\xff\x80a"), vec![Key::Char('a')]);
        assert_eq!(d.feed(b"\x1b"), vec![]);
        assert_eq!(d.flush(), vec![Key::Esc], "a lone Esc at the end is Esc");
        assert_eq!(d.flush(), vec![]);
        assert_eq!(
            d.feed(b"\x1b[\x01"),
            vec![Key::Home],
            "a broken sequence is dropped"
        );
    }

    fn typed(editor: &mut LineEditor, keys: &[u8]) -> Vec<Edit> {
        KeyDecoder::default()
            .feed(keys)
            .into_iter()
            .map(|k| editor.apply(k))
            .collect()
    }

    #[test]
    fn the_editor_edits_submits_and_remembers() {
        let mut e = LineEditor::default();
        let edits = typed(&mut e, b"helo\x1b[Dl\x1b[F!\r");
        assert_eq!(edits.last(), Some(&Edit::Submit("hello!".into())));
        assert!(e.is_empty());
        typed(&mut e, b"second line\r");
        typed(&mut e, b"second line\r");
        assert_eq!(
            e.history(),
            ["hello!", "second line"],
            "a repeat is kept once"
        );

        // Up and Down walk the history and come back to the draft.
        typed(&mut e, b"draft");
        typed(&mut e, b"\x1b[A");
        assert_eq!(e.line(), "second line");
        typed(&mut e, b"\x1b[A");
        assert_eq!(e.line(), "hello!");
        assert_eq!(typed(&mut e, b"\x1b[A"), vec![Edit::Nothing]);
        typed(&mut e, b"\x1b[B");
        assert_eq!(e.line(), "second line");
        typed(&mut e, b"\x1b[B");
        assert_eq!(e.line(), "draft");
        assert_eq!(typed(&mut e, b"\x1b[B"), vec![Edit::Nothing]);

        // Words, line ends, kills.
        typed(&mut e, b"\x15one two three");
        typed(&mut e, b"\x17");
        assert_eq!(e.line(), "one two ");
        typed(&mut e, b"\x1bb\x0b");
        assert_eq!(e.line(), "one ");
        typed(&mut e, b"\x01\x1bf\x1b[3~");
        assert_eq!(e.line(), "one");
        typed(&mut e, b"\x01\x04\x7f");
        assert_eq!(
            e.line(),
            "ne",
            "Ctrl-D deletes under the cursor; Backspace at 0 does nothing"
        );
        assert_eq!(
            typed(&mut e, b"\x05\x06"),
            vec![Edit::Redraw, Edit::Nothing]
        );
        assert_eq!(
            typed(&mut e, b"\x03"),
            vec![Edit::Interrupt { cleared: true }]
        );
        assert_eq!(
            typed(&mut e, b"\x03"),
            vec![Edit::Interrupt { cleared: false }]
        );
        assert_eq!(typed(&mut e, b"\x04"), vec![Edit::Eof]);
        assert_eq!(
            typed(&mut e, b"\x0c\t\x1bx"),
            vec![
                Edit::ClearScreen,
                Edit::Complete,
                Edit::Nothing,
                Edit::Redraw,
            ]
        );
        assert_eq!(
            LineEditor::default().apply(Key::Up),
            Edit::Nothing,
            "no history yet"
        );
    }

    #[test]
    fn a_paste_keeps_its_new_lines_until_enter() {
        let mut e = LineEditor::default();
        let edits = typed(&mut e, b"\x1b[200~line one\r\nline\ttwo\x1b[D\x1b[201~");
        assert_eq!(
            edits.last(),
            Some(&Edit::Redraw),
            "drawn once, when it ends"
        );
        assert_eq!(e.line(), "line one\n\nline two");
        typed(&mut e, b"\x0amore");
        assert_eq!(
            typed(&mut e, b"\r"),
            vec![Edit::Submit("line one\n\nline two\nmore".into())]
        );
    }

    #[test]
    fn tab_completes_slash_commands() {
        let commands = ["/status", "/sessions", "/skills", "/resume"];
        let mut e = LineEditor::default();
        typed(&mut e, b"/re");
        assert!(e.complete(&commands).is_empty());
        assert_eq!(e.line(), "/resume ");

        let mut e = LineEditor::default();
        typed(&mut e, b"/s");
        assert_eq!(e.complete(&commands), ["/status", "/sessions", "/skills"]);
        typed(&mut e, b"t");
        assert!(e.complete(&commands).is_empty());
        assert_eq!(e.line(), "/status ");

        let mut e = LineEditor::default();
        typed(&mut e, b"/se");
        e.complete(&commands);
        assert_eq!(e.line(), "/sessions ");

        let mut shared = LineEditor::default();
        typed(&mut shared, b"/a");
        assert!(shared.complete(&["/approve", "/approvals"]).is_empty());
        assert_eq!(shared.line(), "/approv", "fills in what they share");

        for line in [&b"hello"[..], b"/x", b"/status now"] {
            let mut e = LineEditor::default();
            typed(&mut e, line);
            assert!(e.complete(&commands).is_empty());
            assert_eq!(e.line().as_bytes(), line, "left alone");
        }
    }

    #[test]
    fn a_long_line_scrolls_to_keep_the_cursor_in_view() {
        let mut e = LineEditor::default();
        typed(&mut e, b"short\x0anext");
        assert_eq!(e.render("> ", 2, 80), "\r\x1b[2K> short↵next\r\x1b[12C");
        let mut long = LineEditor::default();
        typed(&mut long, "x".repeat(100).as_bytes());
        let drawn = long.render("> ", 2, 40);
        assert_eq!(
            strip_ansi(&drawn).trim_start_matches('\r'),
            format!("> {}\r", "x".repeat(36)),
            "the end of the line, and the cell the cursor sits in"
        );
        assert!(drawn.ends_with("\x1b[38C"), "{drawn:?}");
        typed(&mut long, b"\x01");
        assert!(long.render("", 0, 40).ends_with("\r"), "cursor at column 0");
    }
}
