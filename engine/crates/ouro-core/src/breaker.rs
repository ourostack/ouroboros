//! Tells the agent when it repeats itself, and ends a turn that has stopped getting anywhere. A
//! turn that keeps getting somewhere has no step limit.

use crate::message::deed;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;

/// 5: Slugger 2026-12-25, only where the harness itself asks again; guess, not measured.
const CUT_OFF_LIMIT: u32 = 5;
/// 50: Slugger 2026-12-25, for a turn nobody is steering any more; guess, not measured.
const NO_PROGRESS_LIMIT: u32 = 50;
/// 1 s: lane ax-and-harness-show 2026-12-25, a wait that returns sooner waited for nothing; guess,
/// not measured.
const WAITED: Duration = Duration::from_secs(1);
/// The call that first carries a note.
const NOTED_FROM: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakReason {
    /// The output limit cut the same reply or call each time the harness asked for it again.
    CutOff,
    /// Every call for a while repeated an earlier one and got the same result.
    NoProgress,
}

impl std::fmt::Display for BreakReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CutOff => write!(
                f,
                "the output token limit cut the same reply or call {CUT_OFF_LIMIT} times"
            ),
            Self::NoProgress => write!(
                f,
                "{NO_PROGRESS_LIMIT} calls in a row repeated earlier ones and got the same results"
            ),
        }
    }
}

#[derive(Default)]
pub struct LoopBreaker {
    steps: u32,
    /// Each call made, by what it asked, with its last result and how many times it was made.
    made: HashMap<String, (String, u32)>,
    /// Calls in a row that repeated an earlier one and got the same result.
    repeats: u32,
    /// How many times each reply or call was cut off since a call last brought something new.
    cut: HashMap<String, u32>,
}

fn digest(parts: [&str; 2]) -> String {
    let mut h = Sha256::new();
    h.update(parts[0]);
    h.update(b"\0");
    h.update(parts[1]);
    format!("{:x}", h.finalize())
}

/// Whether a call spends its time waiting for something, so that no news from it is no loop.
fn waits(name: &str, asked: &str) -> bool {
    name.contains("wait") || asked.contains("sleep")
}

impl LoopBreaker {
    /// Counts one model step.
    pub fn begin_step(&mut self) {
        self.steps += 1;
    }

    pub fn steps(&self) -> u32 {
        self.steps
    }

    /// Records that the output limit cut `what`, before the harness asks for it again.
    pub fn cut_off(&mut self, what: &str) -> Option<BreakReason> {
        let last = self.is_last_cut(what);
        let cut = self.cut.entry(what.into()).or_default();
        *cut += 1;
        last.then_some(BreakReason::CutOff)
    }

    /// Whether the turn ends if `what` is cut off once more.
    pub(crate) fn is_last_cut(&self, what: &str) -> bool {
        self.cut.get(what).copied().unwrap_or_default() + 1 >= CUT_OFF_LIMIT
    }

    /// Records a finished call that took `took`. Returns what to tell the agent beside its result, if it has made
    /// this call before, and why the turn has to end, if it does.
    pub fn record(
        &mut self,
        name: &str,
        input: &Value,
        result: &str,
        took: Duration,
    ) -> (Option<String>, Option<BreakReason>) {
        let asked = deed(name, input).to_string();
        let result = digest(["", result]);
        let made = self.made.entry(digest([name, &asked])).or_default();
        let same = made.0 == result;
        *made = (result, made.1 + 1);
        if !same {
            self.repeats = 0;
            self.cut.clear();
        } else if took < WAITED || !waits(name, &asked) {
            self.repeats += 1;
        }
        let note = (made.1 >= NOTED_FROM).then(|| {
            let result = if same {
                "the result has not changed since the last one"
            } else {
                "the result is different from the last one"
            };
            format!("[same call {} times this turn; {result}]", made.1)
        });
        let broken = (self.repeats >= NO_PROGRESS_LIMIT).then_some(BreakReason::NoProgress);
        (note, broken)
    }
}
