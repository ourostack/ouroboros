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
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink, Turn};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};

const PREFIX: &str = "use:";
/// What chat requests dropped for another's answer used (`model-use:<day>:<model>:<metric>`).
const DROPPED_PREFIX: &str = "model-use:";
/// How long steps took (`step-time:<day>:<who>:<part>:<metric>`).
const STEP_PREFIX: &str = "step-time:";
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
    pruned_through: Mutex<String>,
}

impl UsageLedger {
    pub fn new(store: Arc<ArcStore>) -> Self {
        Self {
            store,
            open_failures: Mutex::new(HashMap::new()),
            pruned_through: Mutex::new(String::new()),
        }
    }

    fn record_discarded_model_usage(&self, event: &TelemetryEvent) -> ouro_arc::Result<()> {
        let model = event
            .attrs
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let base = format!(
            "{DROPPED_PREFIX}{}:{}",
            day_from_ms(event.ts_ms),
            counter_word(model)
        );
        for metric in [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
        ] {
            if let Some(by) = event.attrs.get(metric).and_then(Value::as_u64) {
                self.store
                    .incr_counter(&format!("{base}:discarded_{metric}"), by)?;
            }
        }
        if event.attrs.get("usage_complete").and_then(Value::as_bool) != Some(true) {
            self.store
                .incr_counter(&format!("{base}:incomplete_discarded_usage"), 1)?;
        }
        Ok(())
    }

    /// Adds one step's times to its day: the whole step, the model's reply and the calls.
    fn record_step(&self, event: &TelemetryEvent) -> ouro_arc::Result<()> {
        let number = |k: &str| event.attrs.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (model, calls) = (number("model_ms"), number("calls_ms"));
        let subagent = event.attrs.get("subagent") == Some(&Value::Bool(true));
        let who = if subagent { "sub-agent" } else { "turn" };
        let day = day_from_ms(event.ts_ms);
        self.prune_before(&day, event.ts_ms);
        let (mut adds, mut raises) = (Vec::new(), Vec::new());
        let mut parts = vec![("step", model.saturating_add(calls))];
        // An approved call goes on without the model.
        parts.extend((model > 0).then_some(("model", model)));
        parts.extend((number("calls") > 0).then_some(("calls", calls)));
        for (part, ms) in parts {
            let base = format!("{STEP_PREFIX}{day}:{who}:{part}");
            adds.push((format!("{base}:count"), 1));
            adds.push((format!("{base}:total_ms"), ms));
            adds.extend((ms >= TEN_MINUTES_MS).then(|| (format!("{base}:over_10_min"), 1)));
            adds.extend((ms >= HOUR_MS).then(|| (format!("{base}:over_1_h"), 1)));
            raises.push((format!("{base}:longest_ms"), ms));
        }
        self.store.tally(&adds, &raises)
    }

    pub fn record(&self, ts_ms: u64, surface: &Surface, session: &str, ok: bool) {
        self.record_sized(ts_ms, surface, session, ok, None);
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
        self.record_use(ts_ms, surface, session, ok, bytes, None);
    }

    fn record_use(
        &self,
        ts_ms: u64,
        surface: &Surface,
        session: &str,
        ok: bool,
        bytes: Option<u64>,
        discovery_metric: Option<&str>,
    ) {
        let day = day_from_ms(ts_ms);
        self.prune_before(&day, ts_ms);
        let surface = Surface {
            kind: counter_word(&surface.kind),
            name: counter_word(&surface.name),
        };
        let base = format!("{PREFIX}{day}:{}:{}", surface.kind, surface.name);
        let add = |metric: &str, by: u64| {
            let _ = self.store.incr_counter(&format!("{base}:{metric}"), by);
        };
        add("calls", 1);
        if let Some(metric) = discovery_metric {
            add(metric, 1);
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
        if [PREFIX, DROPPED_PREFIX, STEP_PREFIX].iter().all(|prefix| {
            self.store
                .prune_counters(prefix, &format!("{prefix}{oldest}"))
                .is_ok()
        }) {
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
    #[serde(skip)]
    pub searches: u64,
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
                searches: get("searches"),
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

/// What one model's dropped chat requests used: each lost to another request for the same
/// answer, so no turn's own count has it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DroppedUsage {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Requests whose provider never said all they used, so the tokens above are too few.
    pub requests_not_fully_counted: u64,
}

/// Dropped chat requests over the last `days` days (today included), by model.
pub fn dropped_usage(
    store: &ArcStore,
    now_ms: u64,
    days: u64,
) -> ouro_arc::Result<Vec<DroppedUsage>> {
    let first_day = day_from_ms(now_ms.saturating_sub(days.saturating_sub(1) * DAY_MS));
    let mut models: BTreeMap<String, DroppedUsage> = BTreeMap::new();
    for (key, value) in store.counters_with_prefix(DROPPED_PREFIX)? {
        let mut parts = key[DROPPED_PREFIX.len()..].splitn(3, ':');
        let (Some(day), Some(model), Some(metric)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if day < first_day.as_str() {
            continue;
        }
        let used = models.entry(model.into()).or_insert_with(|| DroppedUsage {
            model: model.into(),
            ..Default::default()
        });
        match metric {
            "discarded_input_tokens" => used.input_tokens += value,
            "discarded_output_tokens" => used.output_tokens += value,
            "discarded_cache_read_tokens" => used.cache_read_tokens += value,
            "discarded_cache_write_tokens" => used.cache_write_tokens += value,
            "incomplete_discarded_usage" => used.requests_not_fully_counted += value,
            _ => {}
        }
    }
    Ok(models.into_values().collect())
}

// What the step counts are split at; neither stops anything. 10 min is as long as one shell command
// may run, and 1 h is where ourostack/ouroboros#5945 has to think again; derived, 2026-12-31.
const TEN_MINUTES_MS: u64 = 600_000;
const HOUR_MS: u64 = 3_600_000;

/// How long steps took: `who` is a `turn` or a `sub-agent`, `part` the whole `step`, the `model`'s
/// reply or the `calls` it asked for. The calls include waiting for sub-agents, whose own steps are
/// here too. A step still running, or cut off by a restart, isn't.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StepTimes {
    pub who: String,
    pub part: String,
    pub count: u64,
    pub mean_ms: u64,
    pub longest_ms: u64,
    pub over_10_min: u64,
    pub over_1_h: u64,
}

/// The first UTC day step times were kept.
pub fn step_times_since(store: &ArcStore) -> ouro_arc::Result<Option<String>> {
    let first = store.counters_with_prefix(STEP_PREFIX)?.into_iter().next();
    Ok(first.and_then(|(name, _)| Some(name[STEP_PREFIX.len()..].split(':').next()?.to_string())))
}

/// Step times over the last `days` days (today included).
pub fn step_times(store: &ArcStore, now_ms: u64, days: u64) -> ouro_arc::Result<Vec<StepTimes>> {
    let first_day = day_from_ms(now_ms.saturating_sub(days.saturating_sub(1) * DAY_MS));
    let mut all: BTreeMap<(String, String), (StepTimes, u64)> = BTreeMap::new();
    for (key, value) in store.counters_with_prefix(STEP_PREFIX)? {
        let parts: Vec<&str> = key[STEP_PREFIX.len()..].split(':').collect();
        let [day, who, part, metric] = parts[..] else {
            continue;
        };
        if day < first_day.as_str() {
            continue;
        }
        let (times, total) = all.entry((who.into(), part.into())).or_default();
        match metric {
            "count" => times.count += value,
            "total_ms" => *total = total.saturating_add(value),
            "longest_ms" => times.longest_ms = times.longest_ms.max(value),
            "over_10_min" => times.over_10_min += value,
            "over_1_h" => times.over_1_h += value,
            _ => {}
        }
    }
    let told = |((who, part), (times, total)): (_, (StepTimes, u64))| StepTimes {
        who,
        part,
        mean_ms: total / times.count.max(1),
        ..times
    };
    Ok(all.into_iter().map(told).collect())
}

/// The first UTC day the ledger holds, so a reader can tell "unused for 30 days" from
/// "counted for less than 30 days". `None` when nothing was counted yet.
pub fn ledger_since(store: &ArcStore) -> ouro_arc::Result<Option<String>> {
    Ok(store
        .counters_with_prefix(PREFIX)?
        .first()
        .and_then(|(name, _)| name[PREFIX.len()..].split(':').next().map(str::to_string)))
}

// 256 events: Copilot 2026-12-27, a few hundred for turn reports and startup diagnostics; guess.
const RECENT_EVENTS: usize = 256;

fn remember(queue: &mut VecDeque<TelemetryEvent>, event: TelemetryEvent) {
    if queue.len() == RECENT_EVENTS {
        queue.pop_front();
    }
    queue.push_back(event);
}

fn label<'a>(s: &'a str, redactor: &SecretRedactor) -> &'a str {
    // 64 bytes: Copilot 2026-12-27, match ouro-eval's telemetry signature bound; derived.
    if (1..=64).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-' | b':')
        })
        && !redactor.contains_secret(s)
    {
        s
    } else {
        "unknown"
    }
}

#[derive(Default)]
struct Capture {
    recent: VecDeque<TelemetryEvent>,
    // Only diagnostics wait for the store, until it opens and while its connection is in use.
    // Debug traffic cannot displace them.
    pending: VecDeque<TelemetryEvent>,
    #[cfg(feature = "test-telemetry")]
    probe: Option<VecDeque<TelemetryEvent>>,
}

/// The daemon keeps recent event names for turn reports. Only warnings, errors,
/// engine turn boundaries and how long turns took to get ready go to the database, separately from
/// the usage counters.
#[derive(Default)]
pub struct LedgerSink {
    capture: Mutex<Capture>,
    ledger: OnceLock<UsageLedger>,
    write_error: Once,
    redactor: Arc<SecretRedactor>,
}

impl LedgerSink {
    pub(crate) fn new(redactor: Arc<SecretRedactor>) -> Self {
        Self {
            redactor,
            capture: Mutex::default(),
            ledger: OnceLock::new(),
            write_error: Once::new(),
        }
    }

    #[cfg(feature = "test-telemetry")]
    pub(crate) fn capture_test_telemetry(&self) {
        let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        capture.probe = Some(VecDeque::new());
    }

    pub fn attach(&self, ledger: UsageLedger) {
        if self.ledger.set(ledger).is_ok() {
            self.flush();
        }
    }

    /// Writes the diagnostics that wait. Those that come while the store is in use, perhaps
    /// by this very thread, wait for the next event or the daemon's next beat.
    pub(crate) fn flush(&self) {
        let Some(ledger) = self.ledger.get() else {
            return;
        };
        let waiting = {
            let capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
            !capture.pending.is_empty()
        };
        if !waiting {
            return;
        }
        let take = || {
            let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut capture.pending).into()
        };
        if let Err(error) = ledger.store.record_daemon_events(take) {
            self.write_error.call_once(|| {
                // Never send a diagnostic about the sink back through the sink.
                let _ = writeln!(
                    std::io::stderr(),
                    "could not write daemon_events in state/ouro.db: {error}"
                );
            });
        }
    }

    pub fn events(&self) -> Vec<TelemetryEvent> {
        let capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(feature = "test-telemetry")]
        if let Some(probe) = &capture.probe {
            return probe.iter().cloned().collect();
        }
        capture.recent.iter().cloned().collect()
    }

    pub fn names(&self) -> Vec<String> {
        let capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        capture.recent.iter().map(|e| e.name.clone()).collect()
    }
}

impl TelemetrySink for LedgerSink {
    fn emit(&self, event: TelemetryEvent) {
        let of_a_turn = matches!(
            (event.component.as_str(), event.name.as_str()),
            (
                "engine",
                "turn_start"
                    | "turn_end"
                    | "first_word_due"
                    | "first_word_from_word_step"
                    | "first_word_from_turn"
                    | "first_word_that_it_is_stuck"
                    | "first_word_none"
            ) | ("providers", "silent_chat_discarded_usage")
        ) || event.component == "engine"
            && event.name.starts_with("first_request_");
        let preparation = event.preparation_summary();
        let tried = event.block_tried();
        let request = event.request_summary();
        let persist = of_a_turn
            || preparation.is_some()
            || request.is_some()
            || tried.is_some()
            || event.level >= Level::Warn;
        let mut summary = TelemetryEvent::new(
            label(&event.component, &self.redactor),
            label(&event.name, &self.redactor),
            event.level,
            event.ts_ms,
        );
        if let Some(numbers) = preparation.or(request) {
            summary = numbers;
        }
        if let Some(block) = event.block_summary().or(tried) {
            summary = block;
        }
        if let Some(turn) = Turn::current() {
            summary = (summary.in_turn()).attr("session_id", self.redactor.redact(&turn.session));
        }
        {
            let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
            #[cfg(feature = "test-telemetry")]
            if let Some(probe) = &mut capture.probe {
                remember(probe, event.clone());
            }
            if persist {
                remember(&mut capture.pending, summary.clone());
            }
            remember(&mut capture.recent, summary);
        }
        if persist {
            self.flush();
        }
        let Some(ledger) = self.ledger.get() else {
            return;
        };
        if event.name == "silent_chat_discarded_usage"
            && let Err(error) = ledger.record_discarded_model_usage(&event)
        {
            self.write_error.call_once(|| {
                let _ = writeln!(
                    std::io::stderr(),
                    "could not record discarded model usage: {error}"
                );
            });
        }
        // Like a use, one that can't be written is dropped.
        if event.component == "engine" && event.name == "step_timed" {
            let _ = ledger.record_step(&event);
        }
        if let Some((surface, session, ok)) = surface_use(&event) {
            let bytes = event.attrs.get("bytes").and_then(Value::as_u64);
            let marked = |key: &str| {
                event.name == "tool_call"
                    && event.attrs.get(key).and_then(Value::as_bool) == Some(true)
            };
            let metric = if marked("tool_search") {
                Some("searches")
            } else if ok && marked("after_search") {
                Some("after_search")
            } else {
                None
            };
            ledger.record_use(event.ts_ms, &surface, &session, ok, bytes, metric);
        }
    }
}

fn surface_use(event: &TelemetryEvent) -> Option<(Surface, String, bool)> {
    let text = |k: &str| event.attrs.get(k).and_then(Value::as_str);
    let flag = |k: &str| event.attrs.get(k).and_then(Value::as_bool);
    let session = || text("session_id").unwrap_or("").to_string();
    match event.name.as_str() {
        "tool_call" => Some((
            Surface {
                kind: "tool".into(),
                name: text("tool")?.into(),
            },
            session(),
            !flag("is_error")?,
        )),
        "surface_use" => Some((
            Surface {
                kind: text("kind")?.into(),
                name: text("surface")?.into(),
            },
            session(),
            flag("ok")?,
        )),
        _ => None,
    }
}
