//! Tells the terminal what the chat is doing, through the Program Status Protocol (OSC 7501).
//!
//! Orca reads these reports and shows the chat as an agent with live status in its sidebar,
//! notifications and `orca agent list`. Other terminals aren't known to read them, so they get
//! none. Spec: <https://www.superlogical.com/rex/docs/build/program-status>

use super::render::{clip, one_line};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

/// Characters of a message. 240: pull request #1544 2026-11-21, kept so both chats look the same
/// in Orca; guess, below the 2048 bytes the protocol allows.
const MAX_MESSAGE: usize = 240;
/// Characters of a title. 48: pull request #1544 2026-11-21, kept so both chats look the same in
/// Orca; guess, below the 192 bytes the protocol allows.
const MAX_TITLE: usize = 48;

/// What the chat is doing.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Report {
    /// Waiting for the person to type.
    Idle,
    /// Running a turn; the tool it is using, if any.
    Working(Option<String>),
    /// Waiting for the person's approval: its checkpoint, and the call.
    Approval(String, String),
    /// The turn ended with this reply.
    Done(String),
    Failed(String),
    /// The chat closed: its row goes.
    Closed,
}

impl Report {
    pub(super) fn using(tool: &str) -> Self {
        Self::Working(Some(format!("Using {}", tool.replace(['_', '-'], " "))))
    }

    /// How a turn ended, from its report or error. `stopped` is whether the person stopped it.
    pub(super) fn ended(result: Result<&Value, &str>, stopped: bool) -> Self {
        let turn = match result {
            _ if stopped => return Self::Idle,
            Err(e) => return Self::Failed(e.into()),
            Ok(turn) => turn,
        };
        if let Some(asked) = turn.get("approval").filter(|a| !a.is_null()) {
            return Self::approval(asked);
        }
        let text = turn["text"].as_str().unwrap_or("");
        let said = text.lines().find(|line| !line.trim().is_empty());
        let early = match turn["status"].as_str().unwrap_or("") {
            "loop_broken" => "The turn repeated itself and was stopped",
            "budget_exceeded" => "The turn reached its token budget",
            "timed_out" => "The turn ran out of time",
            "abandoned" => "The turn was given up",
            _ => "",
        };
        if !early.is_empty() {
            let why = said.map(|line| format!(": {line}")).unwrap_or_default();
            return Self::Failed(format!("{early}{why}"));
        }
        match (turn["status"].as_str(), said) {
            (Some("cancelled"), _) | (_, None) => Self::Idle,
            (Some("refused"), Some(line)) => Self::Failed(line.into()),
            (_, Some(line)) => Self::Done(line.into()),
        }
    }

    /// `asked` is still waiting for the person.
    pub(super) fn approval(asked: &Value) -> Self {
        let tool = asked["tool"].as_str().unwrap_or("tool");
        let call = super::tool_label(tool, &asked["arguments"]);
        let id = asked["checkpoint_id"].as_str().unwrap_or("");
        Self::Approval(id.into(), format!("Approval needed: {call}"))
    }

    fn sequence(&self, title: &str) -> String {
        let (state, message) = match self {
            Self::Idle => ("idle", None),
            Self::Working(message) => ("working", message.as_ref()),
            Self::Approval(_, message) => ("blocked:kind=permission", Some(message)),
            Self::Done(message) => ("done", Some(message)),
            Self::Failed(message) => ("error", Some(message)),
            Self::Closed => return "\x1b]7501;state=clear\x1b\\".into(),
        };
        let mut pairs = format!("state={state}:app=ouro");
        let texts = [
            ("msg", message.map(String::as_str), MAX_MESSAGE),
            ("title", Some(title), MAX_TITLE),
        ];
        for (key, text, max) in texts {
            let text = plain(text.unwrap_or_default(), max);
            if !text.is_empty() {
                pairs.push_str(&format!(":{key}={}", STANDARD.encode(text)));
            }
        }
        format!("\x1b]7501;{pairs}\x1b\\")
    }
}

/// One line without controls: the protocol drops a report whose text holds one.
fn plain(text: &str, max: usize) -> String {
    let text = text.replace(char::is_control, " ");
    clip(&one_line(&text), max)
}

/// The reports of one chat.
#[derive(Default)]
pub(super) struct ProgramStatus {
    on: bool,
    working: bool,
    asking: bool,
    /// The approval reported last, until a report other than working follows it.
    asked: Option<Report>,
    last: String,
}

impl ProgramStatus {
    /// Reports for a chat whose output is a `terminal`, when that is one of Orca's.
    pub(super) fn of(terminal: bool, env: impl Fn(&str) -> Option<String>) -> Self {
        let orca = env("TERM_PROGRAM").as_deref() == Some("Orca")
            || env("ORCA_PANE_KEY").is_some_and(|key| !key.is_empty());
        Self {
            on: terminal && orca,
            ..Self::default()
        }
    }

    pub(super) fn working(&self) -> bool {
        self.working
    }

    /// Whether an approval was the last thing reported.
    pub(super) fn asking(&self) -> bool {
        self.asking
    }

    /// The approval last reported, if it still waits; else one `session` waits for. `list` is
    /// every approval that waits. When it can't be read, the last one counts as waiting.
    pub(super) fn approval_left(
        &self,
        list: Result<Value, String>,
        session: &str,
    ) -> Option<Report> {
        let Ok(list) = list else {
            return self.asked.clone();
        };
        let list = list["approvals"].as_array()?;
        let last = |a: &&Value| match &self.asked {
            Some(Report::Approval(id, _)) => a["checkpoint_id"].as_str() == Some(id.as_str()),
            _ => false,
        };
        let here = |a: &&Value| a["session_id"].as_str() == Some(session);
        let left = list.iter().find(last).or_else(|| list.iter().find(here));
        left.map(Report::approval)
    }

    /// What to write for `report`; `None` when the terminal reads none or already knows.
    pub(super) fn tell(&mut self, report: &Report, title: &str) -> Option<String> {
        if !self.on {
            return None;
        }
        self.working = matches!(report, Report::Working(_));
        self.asking = matches!(report, Report::Approval(..));
        if !self.working {
            self.asked = self.asking.then(|| report.clone());
        }
        let sequence = report.sequence(title);
        if sequence == self.last {
            return None;
        }
        self.last.clone_from(&sequence);
        Some(sequence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_terminal_of_orcas_gets_reports() {
        let told = |terminal, name: &'static str, value: &'static str| {
            let env = move |asked: &str| (asked == name).then(|| value.to_string());
            ProgramStatus::of(terminal, env)
                .tell(&Report::Idle, "a")
                .is_some()
        };
        assert!(told(true, "TERM_PROGRAM", "Orca"));
        assert!(told(true, "ORCA_PANE_KEY", "tab:1"));
        assert!(!told(false, "ORCA_PANE_KEY", "tab:1"));
        assert!(!told(true, "TERM_PROGRAM", "Apple_Terminal"));
        assert!(!told(true, "ORCA_PANE_KEY", ""));
    }

    #[test]
    fn a_turn_ends_as_what_the_person_has_to_know() {
        let ended = |turn: Value| Report::ended(Ok(&turn), false);
        assert_eq!(
            ended(json!({"status": "completed", "text": "\n Two events.\nMore"})),
            Report::Done(" Two events.".into())
        );
        assert_eq!(
            ended(json!({"status": "refused", "text": "No."})),
            Report::Failed("No.".into())
        );
        assert_eq!(
            ended(json!({"status": "completed", "text": ""})),
            Report::Idle
        );
        assert_eq!(
            ended(json!({"status": "cancelled", "text": "half"})),
            Report::Idle
        );
        assert_eq!(
            Report::ended(Err("no network"), false),
            Report::Failed("no network".into())
        );
        assert_eq!(Report::ended(Err("cancelled"), true), Report::Idle);
        assert_eq!(
            ended(json!({"status": "timed_out", "text": ""})),
            Report::Failed("The turn ran out of time".into())
        );
        assert_eq!(
            ended(json!({"status": "loop_broken", "text": "same call"})),
            Report::Failed("The turn repeated itself and was stopped: same call".into())
        );
    }

    #[test]
    fn an_approval_waits_until_it_is_known_to_be_gone() {
        let asked = |id: &str, session: &str| json!({"checkpoint_id": id, "session_id": session, "tool": id, "arguments": {}});
        let list = |asked: &[Value]| Ok(json!({"approvals": asked}));
        let mut status = ProgramStatus::of(true, |_| Some("Orca".into()));
        let pay = Report::approval(&asked("pay", "bills"));
        status.tell(&pay, "a");
        status.tell(&Report::Working(None), "a");
        let both = [asked("other", "chat"), asked("pay", "bills")];
        assert_eq!(status.approval_left(list(&both), "chat"), Some(pay.clone()));
        let down = Err("the daemon is restarting".into());
        assert_eq!(status.approval_left(down, "chat"), Some(pay));
        let other = Report::approval(&both[0]);
        assert_eq!(status.approval_left(list(&both[..1]), "chat"), Some(other));
        assert_eq!(status.approval_left(list(&both[..1]), "bills"), None);
    }

    #[test]
    fn no_text_breaks_out_of_a_report() {
        let sent = Report::Done("a\x1b\\b\u{9c}c\x07".into()).sequence("é");
        let msg = STANDARD.encode("a \\b c");
        let title = STANDARD.encode("é");
        assert_eq!(
            sent,
            format!("\x1b]7501;state=done:app=ouro:msg={msg}:title={title}\x1b\\")
        );
    }
}
