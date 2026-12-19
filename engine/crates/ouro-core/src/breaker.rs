//! Tool-loop breaker: repeat, ping-pong, poll-without-progress, and a hard step cap.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakReason {
    Repeat { signature: String, count: u32 },
    PingPong { a: String, b: String },
    PollNoProgress { tool: String, count: u32 },
    StepCap { max_steps: u32 },
}

impl std::fmt::Display for BreakReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Repeat { signature, count } => {
                write!(f, "the same call `{signature}` repeated {count} times")
            }
            Self::PingPong { a, b } => write!(f, "calls alternated between `{a}` and `{b}`"),
            Self::PollNoProgress { tool, count } => {
                write!(
                    f,
                    "`{tool}` was polled {count} times with an unchanged result"
                )
            }
            Self::StepCap { max_steps } => write!(f, "step cap of {max_steps} reached"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BreakerConfig {
    pub max_steps: u32,
    pub repeat_limit: u32,
    pub pingpong_cycles: u32,
    pub poll_limit: u32,
    /// Tools whose repeated unchanged results mean "waiting on something that is not moving".
    pub poll_tools: Vec<String>,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            max_steps: 100,
            repeat_limit: 5,
            pingpong_cycles: 3,
            poll_limit: 8,
            poll_tools: vec![
                "poll".into(),
                "status".into(),
                "wait".into(),
                "check".into(),
            ],
        }
    }
}

pub struct LoopBreaker {
    cfg: BreakerConfig,
    steps: u32,
    history: Vec<String>,
    poll_results: HashMap<String, (String, u32)>,
    failures: HashMap<String, u32>,
}

pub fn call_signature(name: &str, input: &Value) -> String {
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update(b"\0");
    h.update(input.to_string().as_bytes());
    let digest = h.finalize();
    let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{name}#{short}")
}

impl LoopBreaker {
    pub fn new(cfg: BreakerConfig) -> Self {
        Self {
            cfg,
            steps: 0,
            history: Vec::new(),
            poll_results: HashMap::new(),
            failures: HashMap::new(),
        }
    }

    /// Counts one model step; the cap fires before another model call is made.
    pub fn begin_step(&mut self) -> Option<BreakReason> {
        if self.steps >= self.cfg.max_steps {
            return Some(BreakReason::StepCap {
                max_steps: self.cfg.max_steps,
            });
        }
        self.steps += 1;
        None
    }

    pub fn steps(&self) -> u32 {
        self.steps
    }

    fn is_poll(&self, name: &str) -> bool {
        self.cfg
            .poll_tools
            .iter()
            .any(|p| name.contains(p.as_str()))
    }

    /// Counts a failed call of tool `name`; true on its second failure this turn, when it is
    /// broken rather than a blip.
    pub fn record_failure(&mut self, name: &str) -> bool {
        let n = self.failures.entry(name.to_string()).or_default();
        *n += 1;
        *n == 2
    }

    /// Records a finished tool call and its result.
    pub fn record(&mut self, name: &str, input: &Value, result: &str) -> Option<BreakReason> {
        let sig = call_signature(name, input);
        self.history.push(sig.clone());

        let result_sig = call_signature("result", &Value::String(result.to_string()));
        let is_poll = self.is_poll(name);
        if is_poll {
            let entry = self
                .poll_results
                .entry(sig.clone())
                .or_insert((result_sig.clone(), 0));
            if entry.0 == result_sig {
                entry.1 += 1;
            } else {
                *entry = (result_sig, 1);
            }
            if entry.1 >= self.cfg.poll_limit {
                return Some(BreakReason::PollNoProgress {
                    tool: name.to_string(),
                    count: entry.1,
                });
            }
        }

        // Polling with changing results is progress; only the no-progress check judges it.
        // That holds for repeats and for alternation, such as waiting on two jobs in turn.
        let repeat = self.history.iter().rev().take_while(|s| **s == sig).count() as u32;
        if !is_poll && repeat >= self.cfg.repeat_limit {
            return Some(BreakReason::Repeat {
                signature: sig,
                count: repeat,
            });
        }

        let window = (self.cfg.pingpong_cycles * 2) as usize;
        if self.history.len() >= window {
            let tail = &self.history[self.history.len() - window..];
            let (a, b) = (&tail[0], &tail[1]);
            let polls = |s: &str| self.is_poll(s.rsplit_once('#').map_or(s, |(name, _)| name));
            if a != b
                && !polls(a)
                && !polls(b)
                && tail
                    .iter()
                    .enumerate()
                    .all(|(i, s)| s == if i % 2 == 0 { a } else { b })
            {
                return Some(BreakReason::PingPong {
                    a: a.clone(),
                    b: b.clone(),
                });
            }
        }
        None
    }
}
