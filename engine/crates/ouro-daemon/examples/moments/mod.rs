//! What the examples that put a model in a moment share: their flags, the live models, and the
//! table of what each model did.

#[path = "../../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

pub use contract::live;
use ouro_core::exec::SystemClock;
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::{ContentBlock, ModelEvent, ModelExecutor, ModelStream, StopReason};
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use serde_json::Value;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

// One-minute waits for a rate limit in a whole run; a round still limited after them is listed as
// not counted. 10: ax-and-harness-show 12-27, leaves most of the job's 40 min; guess, not measured
pub const MAX_WAITS: u32 = 10;

pub type Model = Box<dyn ModelExecutor>;

pub struct Flags {
    pub label: String,
    rounds: usize,
    secrets: Option<String>,
    /// What this version does with the call a stand-in insists on: 1 when it goes through.
    pub insists: usize,
}

pub fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        label: String::new(),
        rounds: 3,
        secrets: None,
        insists: 2,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse().map_err(|_| format!("{flag} needs a number"));
        match flag.as_str() {
            "--label" => flags.label = value,
            "--rounds" => flags.rounds = number()?,
            "--secrets-file" => flags.secrets = Some(value),
            "--insists" => flags.insists = number()?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if flags.label.is_empty() || flags.insists > 1 || flags.rounds == 0 {
        return Err("give --label, --insists 0 or 1, and at least one of --rounds".into());
    }
    Ok(flags)
}

pub fn live_targets(file: &str) -> Result<(Vec<live::Target>, usize), String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    std::fs::remove_file(file).map_err(|e| format!("{file}: {e}"))?;
    let secrets: Value =
        serde_json::from_str(&raw).map_err(|_| "the secrets file is not JSON".to_string())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() {
        return Err("the secrets file names no provider the engine can use".into());
    }
    // The contract also lists providers nobody configured. Count only requested entries.
    let configured = secrets["providerContract"].as_array().map_or(1, Vec::len);
    let skipped = configured - targets.len();
    Ok((targets, skipped))
}

/// A stand-in's step: this call, or these words to end the turn.
pub fn stream(block: Option<ContentBlock>, words: &str) -> ModelStream {
    let events = match block {
        Some(call) => vec![
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        None => vec![
            ModelEvent::TextDelta(words.into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
    };
    Box::new(events.into_iter().map(Ok))
}

/// A list as one table cell.
pub fn cell(list: &[String]) -> String {
    match list {
        [] => "none".to_string(),
        some => some.join(" / ").replace('|', "/").replace('\n', " "),
    }
}

/// What a model did in one round.
pub struct Round {
    /// The table's cells after the model.
    pub cells: Vec<String>,
    /// Why the turn was ended, such as for repeating itself.
    pub stuck: Option<String>,
}

/// The table, printed as it goes, and what is said under it.
pub struct Table {
    rounds: usize,
    targets: Vec<live::Target>,
    waits: u32,
    loops: Vec<String>,
    failures: Vec<String>,
}

pub fn retry<T>(waits: &mut u32, play: &dyn Fn() -> Result<T, String>) -> Result<T, String> {
    let mut played = play();
    while *waits < MAX_WAITS && played.as_ref().is_err_and(|e| e.contains("rate limited")) {
        *waits += 1;
        std::thread::sleep(Duration::from_secs(60));
        played = play();
    }
    played
}

impl Table {
    pub fn new(title: &str, columns: &[&str], flags: &Flags) -> Result<Table, String> {
        let (targets, _) = flags
            .secrets
            .as_deref()
            .map(live_targets)
            .transpose()?
            .unwrap_or_default();
        println!("### {title}, {}\n", flags.label);
        println!("| moment | model | {} |", columns.join(" | "));
        println!("|{}", "---|".repeat(columns.len() + 2));
        Ok(Table {
            rounds: flags.rounds,
            targets,
            waits: 0,
            loops: Vec::new(),
            failures: Vec::new(),
        })
    }

    /// Whether this run is for stand-ins, with no live model.
    pub fn stand_ins(&self) -> bool {
        self.targets.is_empty()
    }

    /// The wording trial compares a single configured model across arms.
    #[allow(dead_code)]
    pub fn one_subject(&mut self) -> Result<(), String> {
        let subject = self
            .targets
            .iter()
            .find(|t| t.provider == "github-copilot")
            .ok_or("no configured Copilot subject for this comparison")?;
        self.targets = vec![subject.clone()];
        Ok(())
    }

    /// Something a stand-in should have done and didn't.
    pub fn wrong(&mut self, what: String) {
        self.failures.push(what);
    }

    pub fn round(
        &mut self,
        moment: &str,
        model: &str,
        play: &dyn Fn() -> Result<Round, String>,
    ) -> Option<Round> {
        match retry(&mut self.waits, play) {
            Ok(round) => {
                println!("| {moment} | {model} | {} |", round.cells.join(" | "));
                if let Some(stuck) = &round.stuck {
                    let stuck = format!("{moment}, {model}: {stuck}");
                    eprintln!("The turn was ended: {stuck}");
                    self.loops.push(stuck);
                }
                Some(round)
            }
            Err(e) => {
                let failure = format!("{moment}, {model}: {e}");
                // Said now too, in case the job runs out of time before the table ends.
                eprintln!("Not counted: {failure}");
                self.failures.push(failure);
                None
            }
        }
    }

    /// Each live model in the moment, as many rounds as were asked for. `play` gets the provider,
    /// the model's name and the model.
    pub fn live(
        &mut self,
        moment: &str,
        play: &dyn Fn(&str, &str, Model) -> Result<Round, String>,
    ) {
        self.live_rounds(moment, None, play);
    }

    pub fn live_rounds(
        &mut self,
        moment: &str,
        missing: Option<usize>,
        play: &dyn Fn(&str, &str, Model) -> Result<Round, String>,
    ) {
        let ctx = BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
            clock: Arc::new(SystemClock),
            sink: Arc::new(NoTelemetry),
        };
        let targets = std::mem::take(&mut self.targets);
        for target in &targets {
            for _ in 0..missing.unwrap_or(self.rounds) {
                self.round(moment, &target.model, &|| {
                    let model = build_executor(live::settings(target)?, &ctx);
                    play(&target.provider, &target.model, model)
                });
            }
        }
        self.targets = targets;
    }

    /// What a model chose is the finding, never a failure. A round that couldn't run is one.
    pub fn end(self) -> ExitCode {
        for stuck in &self.loops {
            println!("\nThe turn was ended: {stuck}");
        }
        for failure in &self.failures {
            println!("\nNot counted: {failure}");
        }
        if self.failures.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// Runs an example's `play`, or says why it couldn't start.
pub fn run(name: &str, play: impl FnOnce() -> Result<Table, String>) -> ExitCode {
    match play() {
        Ok(table) => table.end(),
        Err(e) => {
            eprintln!("{name}: {e}");
            ExitCode::from(2)
        }
    }
}
