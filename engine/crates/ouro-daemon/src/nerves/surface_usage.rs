//! Usage ledger: how agents actually use each agent-facing surface (nerves).
//!
//! Every use of a tool, MCP tool, CLI command, skill or prompt section adds to day-bucketed
//! counters in the agent's own arc store (`use:<day>:<kind>:<name>:<metric>`). Counts only:
//! no arguments, output or message text ever enter the ledger. `ouro-v2 ax usage` reads it
//! back joined with the declared surfaces, so a surface nobody used shows as 0.
//!
//! Retries, recoveries and abandonments are per session: a use after a failure of the same
//! surface in the same session is a retry; the first success after that failure is a
//! recovery, and the time from the first failure to it is the time to success; a failure
//! never recovered is abandoned (failures opened minus recoveries).

use ouro_arc::{ArcStore, day_from_ms};
use ouro_core::telemetry::{MemorySink, TelemetryEvent, TelemetrySink};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

const PREFIX: &str = "use:";
/// Days of usage the ledger keeps; older day buckets are deleted as new days arrive.
pub const RETAIN_DAYS: u64 = 90;
const DAY_MS: u64 = 86_400_000;
/// Open failures remembered at once; past this, the oldest half is forgotten.
const MAX_OPEN_FAILURES: usize = 4_096;

/// One agent-facing surface: its kind (`tool`, `mcp`, `cli`, `skill`, `prompt`) and name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct Surface {
    pub kind: String,
    pub name: String,
}

/// Writes uses into the arc store's counters. Recording never fails a caller: a use that
/// cannot be written is dropped, because telemetry must never break the work it measures.
pub struct UsageLedger {
    store: Arc<ArcStore>,
    /// (session, surface) -> when its open failure started.
    open_failures: Mutex<HashMap<(String, Surface), u64>>,
    /// Deferred tools from the last search, consumed on first success in that turn.
    found: Mutex<HashMap<String, HashSet<String>>>,
    pruned_through: Mutex<String>,
}

impl UsageLedger {
    pub fn new(store: Arc<ArcStore>) -> Self {
        Self {
            store,
            open_failures: Mutex::new(HashMap::new()),
            found: Mutex::new(HashMap::new()),
            pruned_through: Mutex::new(String::new()),
        }
    }

    pub fn record(&self, ts_ms: u64, surface: &Surface, session: &str, ok: bool) {
        self.record_sized(ts_ms, surface, session, ok, None);
    }

    fn discovery(&self, event: &TelemetryEvent) {
        let Some(session) = event.attrs.get("session_id").and_then(Value::as_str) else {
            return;
        };
        if matches!(event.name.as_str(), "turn_start" | "turn_end") {
            if let Ok(mut found) = self.found.lock() {
                found.remove(session);
            }
        } else if event.name == "tool_call"
            && event.attrs.get("tool").and_then(Value::as_str) == Some("find_tools")
            && let Ok(mut found) = self.found.lock()
        {
            found.remove(session);
            if let Some(names) = event.attrs.get("found").and_then(Value::as_array)
                && !names.is_empty()
            {
                found.insert(
                    session.into(),
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                );
            }
        }
    }

    /// [`record`](Self::record), adding `bytes` to the surface's size when the use has one
    /// (a prompt section's rendered length).
    pub fn record_sized(
        &self,
        ts_ms: u64,
        surface: &Surface,
        session: &str,
        ok: bool,
        bytes: Option<u64>,
    ) {
        let day = day_from_ms(ts_ms);
        self.prune_before(&day, ts_ms);
        let after_search = ok
            && surface.kind == "tool"
            && surface.name != "find_tools"
            && self.found.lock().is_ok_and(|mut found| {
                found
                    .get_mut(session)
                    .is_some_and(|set| set.remove(&surface.name))
            });
        let surface = Surface {
            kind: counter_word(&surface.kind),
            name: counter_word(&surface.name),
        };
        let base = format!("{PREFIX}{day}:{}:{}", surface.kind, surface.name);
        let add = |metric: &str, by: u64| {
            let _ = self.store.incr_counter(&format!("{base}:{metric}"), by);
        };
        add("calls", 1);
        if after_search {
            add("after_search", 1);
        }
        if let Some(bytes) = bytes {
            add("bytes", bytes);
        }
        if !ok {
            add("errors", 1);
        }
        let Ok(mut open) = self.open_failures.lock() else {
            return;
        };
        let key = (session.to_string(), surface);
        match (open.get(&key).copied(), ok) {
            (Some(_), false) => add("retries", 1),
            (Some(since), true) => {
                open.remove(&key);
                add("retries", 1);
                add("recovered", 1);
                add("ms_to_success", ts_ms.saturating_sub(since));
            }
            (None, false) => {
                if open.len() >= MAX_OPEN_FAILURES {
                    let mut starts: Vec<u64> = open.values().copied().collect();
                    starts.sort_unstable();
                    let cutoff = starts[starts.len() / 2];
                    open.retain(|_, since| *since > cutoff);
                }
                open.insert(key, ts_ms);
                add("failed", 1);
            }
            (None, true) => {}
        }
    }

    fn prune_before(&self, day: &str, ts_ms: u64) {
        let Ok(mut through) = self.pruned_through.lock() else {
            return;
        };
        if through.as_str() == day {
            return;
        }
        let oldest = day_from_ms(ts_ms.saturating_sub(RETAIN_DAYS * DAY_MS));
        if self
            .store
            .prune_counters(PREFIX, &format!("{PREFIX}{oldest}"))
            .is_ok()
        {
            *through = day.to_string();
        }
    }
}

/// Counter names allow `[A-Za-z0-9_.-]` in a name part; anything else becomes `-`.
pub fn counter_word(raw: &str) -> String {
    let word: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if word.is_empty() { "-".into() } else { word }
}

/// One surface's use over a window, as `ouro-v2 ax usage` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SurfaceUsage {
    pub kind: String,
    pub name: String,
    pub calls: u64,
    pub after_search: u64,
    pub errors: u64,
    pub retries: u64,
    pub recovered: u64,
    pub abandoned: u64,
    pub mean_ms_to_success: Option<u64>,
    /// Mean size per use, for uses that report one (prompt sections, in bytes).
    pub mean_bytes: Option<u64>,
    /// The last UTC day it was used, if it was used in the window.
    pub last_used: Option<String>,
}

/// Usage over the last `days` days (today included), joined with `declared` so a declared
/// surface nobody used appears with 0 calls. Least-used surfaces come first.
pub fn usage_report(
    store: &ArcStore,
    now_ms: u64,
    days: u64,
    declared: &[Surface],
) -> ouro_arc::Result<Vec<SurfaceUsage>> {
    Ok(usage_from_counters(
        store.counters_with_prefix(PREFIX)?,
        now_ms,
        days,
        declared,
    ))
}

/// [`usage_report`] over ledger counters already read; with none, every declared surface
/// at 0 (a bundle whose database does not exist yet).
pub fn usage_from_counters(
    counters: Vec<(String, u64)>,
    now_ms: u64,
    days: u64,
    declared: &[Surface],
) -> Vec<SurfaceUsage> {
    let first_day = day_from_ms(now_ms.saturating_sub(days.saturating_sub(1) * DAY_MS));
    let mut sums: BTreeMap<Surface, (BTreeMap<String, u64>, Option<String>)> = declared
        .iter()
        .map(|s| {
            let s = Surface {
                kind: counter_word(&s.kind),
                name: counter_word(&s.name),
            };
            (s, Default::default())
        })
        .collect();
    for (key, value) in counters {
        let Some((day, rest)) = key[PREFIX.len()..].split_once(':') else {
            continue;
        };
        if day < first_day.as_str() {
            continue;
        }
        let Some((surface, metric)) = rest.rsplit_once(':') else {
            continue;
        };
        let Some((kind, name)) = surface.split_once(':') else {
            continue;
        };
        let entry = sums
            .entry(Surface {
                kind: kind.into(),
                name: name.into(),
            })
            .or_default();
        *entry.0.entry(metric.into()).or_default() += value;
        if metric == "calls" && entry.1.as_deref().is_none_or(|last| last < day) {
            entry.1 = Some(day.into());
        }
    }
    let mut out: Vec<SurfaceUsage> = sums
        .into_iter()
        .map(|(surface, (m, last_used))| {
            let get = |k: &str| m.get(k).copied().unwrap_or(0);
            let recovered = get("recovered");
            SurfaceUsage {
                kind: surface.kind,
                name: surface.name,
                calls: get("calls"),
                after_search: get("after_search"),
                errors: get("errors"),
                retries: get("retries"),
                recovered,
                abandoned: get("failed").saturating_sub(recovered),
                mean_ms_to_success: (recovered > 0).then(|| get("ms_to_success") / recovered),
                mean_bytes: m.get("bytes").map(|b| b / get("calls").max(1)),
                last_used,
            }
        })
        .collect();
    out.sort_by(|a, b| (a.calls, &a.kind, &a.name).cmp(&(b.calls, &b.kind, &b.name)));
    out
}

/// The first UTC day the ledger holds, so a reader can tell "unused for 30 days" from
/// "counted for less than 30 days". `None` when nothing was counted yet.
pub fn ledger_since(store: &ArcStore) -> ouro_arc::Result<Option<String>> {
    Ok(store
        .counters_with_prefix(PREFIX)?
        .first()
        .and_then(|(name, _)| name[PREFIX.len()..].split(':').next().map(str::to_string)))
}

/// The daemon's telemetry sink: keeps every event in memory, as before, and records each
/// surface use in the ledger once the arc store is open ([`LedgerSink::attach`]).
///
/// It reads two events: the turn loop's `tool_call` (`tool`, `is_error`, `session_id`) and
/// `surface_use` (`kind`, `surface`, `ok`, `session_id`, optional `bytes`), which every
/// other door emits.
#[derive(Default)]
pub struct LedgerSink {
    memory: MemorySink,
    ledger: OnceLock<UsageLedger>,
}

impl LedgerSink {
    pub fn attach(&self, ledger: UsageLedger) {
        let _ = self.ledger.set(ledger);
    }

    pub fn events(&self) -> Vec<TelemetryEvent> {
        self.memory.events()
    }

    pub fn names(&self) -> Vec<String> {
        self.memory.names()
    }
}

impl TelemetrySink for LedgerSink {
    fn emit(&self, event: TelemetryEvent) {
        if let Some(ledger) = self.ledger.get() {
            ledger.discovery(&event);
            if let Some((surface, session, ok)) = surface_use(&event) {
                let bytes = event.attrs.get("bytes").and_then(Value::as_u64);
                ledger.record_sized(event.ts_ms, &surface, &session, ok, bytes);
            }
        }
        self.memory.emit(event);
    }
}

fn surface_use(event: &TelemetryEvent) -> Option<(Surface, String, bool)> {
    let text = |k: &str| event.attrs.get(k).and_then(Value::as_str);
    let flag = |k: &str| event.attrs.get(k).and_then(Value::as_bool);
    let session = text("session_id").unwrap_or("").to_string();
    match event.name.as_str() {
        "tool_call" => Some((
            Surface {
                kind: "tool".into(),
                name: text("tool")?.into(),
            },
            session,
            !flag("is_error")?,
        )),
        "surface_use" => Some((
            Surface {
                kind: text("kind")?.into(),
                name: text("surface")?.into(),
            },
            session,
            flag("ok")?,
        )),
        _ => None,
    }
}
