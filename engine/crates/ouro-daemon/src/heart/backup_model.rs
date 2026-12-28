//! Tells a turn that its lane's own model is out and a backup model is answering it. Without
//! this the agent finds out only when someone notices how it writes.

use crate::models::write_atomically;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{Clock, ModelError, OnBackup, StandIn};
use ouro_providers::is_sign_in_turned_away;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Where a bundle's `state/` keeps the outages the agent has been told it may mention, by the
/// `provider/model` that was out.
pub const TOLD_FILE: &str = "backup-model-told.json";

/// After the model came back, how soon a new outage may be mentioned again, so one that comes and
/// goes is said once.
// 24 h: `NOTICE_INTERVAL_MS` of v1's fallback notice (commit 3f17ee93e), a guess carried over.
const AGAIN_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
struct Told {
    told_ms: u64,
    /// The model has answered since.
    over: bool,
}

type AllTold = BTreeMap<String, Told>;

/// One turn's [`OnBackup`].
pub(crate) struct Notice {
    path: PathBuf,
    /// This turn answers someone the agent may mention it to.
    family: bool,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
    /// Whether this turn may mention it, settled by its first step on a backup.
    may_mention: Mutex<Option<bool>>,
    /// The model a backup said or did something in place of, this turn.
    stood_in_for: Mutex<Option<String>>,
}

impl Notice {
    pub(crate) fn new(
        root: &Path,
        family: bool,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn TelemetrySink>,
    ) -> Self {
        Self {
            path: root.join("state").join(TOLD_FILE),
            family,
            clock,
            sink,
            may_mention: Mutex::new(None),
            stood_in_for: Mutex::new(None),
        }
    }

    fn read(&self) -> AllTold {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn write(&self, told: &AllTold) {
        let written = serde_json::to_string_pretty(told)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                let dir = self.path.parent().unwrap_or(&self.path);
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                write_atomically(&self.path, &text)
            });
        if let Err(e) = written {
            self.sink.emit(
                TelemetryEvent::new(
                    "daemon",
                    "backup_model_told_unsaved",
                    Level::Warn,
                    self.clock.now_ms(),
                )
                .attr("error", e),
            );
        }
    }

    fn may_mention(&self, main: &str) -> bool {
        let now = self.clock.now_ms();
        *lock(&self.may_mention).get_or_insert_with(|| {
            self.family
                && self
                    .read()
                    .get(main)
                    .is_none_or(|t| t.over && now.saturating_sub(t.told_ms) >= AGAIN_MS)
        })
    }
}

impl OnBackup for Notice {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        let (main, _) = stand_in.out.first()?;
        let out: Vec<String> = stand_in
            .out
            .iter()
            .map(|(model, why)| format!("{model} ({})", cause(why)))
            .collect();
        let mention = if self.may_mention(main) {
            "If you're writing to them and haven't said so yet in this turn, you can mention it \
             once, in one short line of your own words."
        } else {
            "No need to bring it up; if someone asks, say so plainly."
        };
        Some(format!(
            "[harness: backup model] {} is answering this step in place of your own model. Out: \
             {}. {mention}",
            stand_in.backup,
            out.join(", "),
        ))
    }

    fn answered(&self, main: &str, by_backup: bool) {
        if by_backup {
            *lock(&self.stood_in_for) = Some(main.to_string());
            return;
        }
        let mut told = self.read();
        if let Some(t) = told.get_mut(main).filter(|t| !t.over) {
            t.over = true;
            self.write(&told);
        }
    }

    /// Any step may be the last a turn gets, so the mention counts as made only once the turn is
    /// complete, however it ended. Two chats that start at once may both make it.
    fn turn_completed(&self, spoke: bool) {
        let Some(main) = lock(&self.stood_in_for).take().filter(|_| spoke) else {
            return;
        };
        let mut told = self.read();
        if !self.may_mention(&main) || told.get(&main).is_some_and(|t| !t.over) {
            return;
        }
        let told_ms = self.clock.now_ms();
        told.insert(
            main,
            Told {
                told_ms,
                over: false,
            },
        );
        self.write(&told);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a model didn't answer, in words that quote nothing the provider sent.
fn cause(why: &ModelError) -> &'static str {
    match why {
        why if is_sign_in_turned_away(why) => "it refused the sign-in",
        ModelError::QuotaExhausted(_) => "no quota left",
        ModelError::RateLimited { .. } => "rate limited",
        ModelError::UnsupportedModel(_) => "not offered any more",
        ModelError::Unavailable(_) | ModelError::Unreachable(_) => "not reachable",
        _ => "it could not answer",
    }
}
