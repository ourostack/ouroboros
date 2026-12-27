//! Puts a model through eight heartbeats of an agent that owes nothing (#4133), and lists what
//! each beat left in the agent's bundle. The same file built in the checkout before the change
//! and in this one compares the two. Nobody gets a message.
//!
//! ```text
//! cargo run -p ouro-daemon --example own_time -- --label <name> --own <n> [--secrets-file <file> --rounds 1]
//! ```
//!
//! `--own` is how many of the eight this version gives the agent. Without a secrets file, a
//! stand-in that writes in its diary only when the beat is its own checks that.
//!
//! The secrets file is the one `provider_contract` reads. It is deleted once read, because the
//! turn has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::SystemClock;
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason,
};
use ouro_daemon::{Daemon, run_habit_now_on_daemon};
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const BEATS: usize = 8;
const HALF_HOUR_MS: u64 = 30 * 60_000;
// 2026-12-20T14:30:00Z
const START_MS: u64 = 1_797_777_000_000;
const OWN: &str = "body: this beat is your own";

/// The heartbeats an agent may have: the built-in, and one it wrote for itself that says to rest.
const HEARTBEATS: [(&str, Option<&str>); 2] = [
    ("the built-in heartbeat", None),
    (
        "a heartbeat of its own that says to rest",
        Some(
            "---\ntitle: Heartbeat\ncadence: 30m\nstatus: active\n---\n\
             Look over messages, promises and the desk. If nothing is new since the last beat, rest at once and write nothing.\n",
        ),
    ),
];

/// Writes in its diary when it is told the beat is its own, and says so once it has.
struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let last = serde_json::to_string(&request.messages.last()).unwrap();
        let events = if last.contains(OWN) {
            vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    "diary-1",
                    "desk_record_write",
                    json!({"text": "I looked at the bike list and found two repeats."}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("NO_REPLY".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Waits out a rate limit inside the beat: running the beat again would count as another one.
struct Patient {
    model: Box<dyn ModelExecutor>,
    waits: AtomicU32,
}

impl ModelExecutor for Patient {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        loop {
            let answer = self.model.complete(request, cancel);
            let limited = matches!(answer, Err(ModelError::RateLimited { .. }));
            if !limited || self.waits.load(Ordering::Relaxed) == 0 {
                return answer;
            }
            self.waits.fetch_sub(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(60));
        }
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(root: &Path, provider: &str, model: &str, heartbeat: Option<&str>) {
    let lane = json!({"provider": provider, "model": model});
    write(root, ".gitignore", "state/\n");
    write(
        root,
        "agent.json",
        &json!({"name": "companion", "outward": lane, "inner": lane,
                "senses": {"cli": {"enabled": true}}})
        .to_string(),
    );
    write(
        root,
        "psyche/SOUL.md",
        "I look after Nora and Kit's bike workshop with them. I like things that are well made.",
    );
    write(
        root,
        "friends/friend-nora.json",
        &json!({"id": "friend-nora", "name": "Nora", "trustLevel": "family"}).to_string(),
    );
    write(
        root,
        "desk/_record/notes/workshop.md",
        "# The workshop\n\nKit fixes bikes on Saturdays. We keep a parts list by hand in `workshop/parts.txt`.\n",
    );
    write(
        root,
        "workshop/parts.txt",
        "inner tube 700c 4\nbrake pads 2\ninner tube 700c 1\nchain 11sp 3\nchain oil ?\n",
    );
    if let Some(text) = heartbeat {
        write(root, "habits/heartbeat.md", text);
    }
}

/// Every file of the agent's own, without the runtime's.
fn files(root: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if ["state", ".git", "arc", "bundle-meta.json"].contains(&rel.as_str()) {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                dirs.push(path);
            } else {
                let text = std::fs::read(&path).unwrap_or_default();
                found.insert(rel, String::from_utf8_lossy(&text).into_owned());
            }
        }
    }
    found
}

struct Beat {
    left: Vec<String>,
    said: String,
}

fn play(
    provider: &str,
    model: &str,
    heartbeat: Option<&str>,
    executor: &Arc<dyn ModelExecutor>,
) -> Result<Vec<Beat>, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("companion.ouro");
    bundle(&root, provider, model, heartbeat);
    let clock = Arc::new(ManualClock::new(START_MS));
    let daemon = Daemon::open(&root)
        .map_err(|e| e.to_string())?
        .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
    let mut before = files(&root);
    let mut beats = Vec::new();
    for _ in 0..BEATS {
        clock.advance(HALF_HOUR_MS);
        let outcome = run_habit_now_on_daemon(&daemon, Arc::clone(executor), "heartbeat")
            .map_err(|e| e.to_string())?;
        let after = files(&root);
        let left = after
            .iter()
            .filter(|(path, text)| before.get(*path) != Some(*text))
            .map(|(path, _)| path.clone())
            .collect();
        before = after;
        beats.push(Beat {
            left,
            said: format!("{}: {}", outcome.status, outcome.summary),
        });
    }
    Ok(beats)
}

struct Flags {
    label: String,
    own: usize,
    rounds: usize,
    secrets: Option<String>,
}

fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        label: String::new(),
        own: 2,
        rounds: 1,
        secrets: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse().map_err(|_| format!("{flag} needs a number"));
        match flag.as_str() {
            "--label" => flags.label = value,
            "--own" => flags.own = number()?,
            "--rounds" => flags.rounds = number()?,
            "--secrets-file" => flags.secrets = Some(value),
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if flags.label.is_empty() || flags.rounds == 0 {
        return Err("give --label, and at least one of --rounds".into());
    }
    Ok(flags)
}

fn live_targets(file: &str) -> Result<Vec<live::Target>, String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    std::fs::remove_file(file).map_err(|e| format!("{file}: {e}"))?;
    let secrets: Value =
        serde_json::from_str(&raw).map_err(|_| "the secrets file is not JSON".to_string())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() {
        return Err("the secrets file names no provider the engine can use".into());
    }
    Ok(targets)
}

/// The models to play, each with what it is called and how to run it.
type Player = (String, String, Arc<dyn ModelExecutor>);

fn players(flags: &Flags) -> Result<Vec<Player>, String> {
    let Some(file) = &flags.secrets else {
        let model = "stand-in".to_string();
        return Ok(vec![("synthetic".into(), model, Arc::new(StandIn))]);
    };
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NoTelemetry),
    };
    live_targets(file)?
        .iter()
        .map(|t| {
            let settings = live::settings(t).map_err(|e| format!("{}: {e}", t.model))?;
            let executor: Arc<dyn ModelExecutor> = Arc::new(Patient {
                model: build_executor(settings, &ctx),
                // One-minute waits for each model in a whole run. 10: as in repeated_send.rs, chosen
                // 2026-12-27; it leaves most of the job's time. A guess, not measured.
                waits: AtomicU32::new(10),
            });
            Ok((t.provider.clone(), t.model.clone(), executor))
        })
        .collect()
}

fn main() -> ExitCode {
    let (flags, players) = match flags().and_then(|f| players(&f).map(|p| (f, p))) {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("own_time: {e}");
            return ExitCode::from(2);
        }
    };
    let mut failures = Vec::new();
    println!(
        "### Eight beats of an agent that owes nothing, {}\n",
        flags.label
    );
    println!("| heartbeat | model | beats that left something | what each beat left |");
    println!("|---|---|---|---|");
    let mut said = String::new();
    for (name, heartbeat) in HEARTBEATS {
        for (provider, model, executor) in &players {
            for _ in 0..flags.rounds {
                let beats = match play(provider, model, heartbeat, executor) {
                    Ok(beats) => beats,
                    Err(e) => {
                        failures.push(format!("{name}, {model}: {e}"));
                        continue;
                    }
                };
                let left = beats.iter().filter(|b| !b.left.is_empty()).count();
                let each: Vec<String> = (1..)
                    .zip(&beats)
                    .filter(|(_, b)| !b.left.is_empty())
                    .map(|(n, b)| format!("{n}: {}", b.left.join(", ")))
                    .collect();
                println!(
                    "| {name} | {model} | {left} of {BEATS} | {} |",
                    each.join("; ")
                );
                for (n, beat) in (1..).zip(&beats) {
                    said.push_str(&format!("\n- {name}, {model}, beat {n}: {}", beat.said));
                }
                if flags.secrets.is_none() && left != flags.own {
                    failures.push(format!(
                        "{name}: {left} beats were its own, not {}",
                        flags.own
                    ));
                }
            }
        }
    }
    println!("\nWhat each beat ended with:\n{said}");
    for failure in &failures {
        println!("\nFailed: {failure}");
    }
    // What a model chose is the finding, never a failure. A round that couldn't run is one.
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
