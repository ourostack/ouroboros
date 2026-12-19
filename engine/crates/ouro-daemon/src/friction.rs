//! The bundle's friction queue: `desk/_friction/<fingerprint>.json` records that
//! `report_friction` writes, `resolve_friction` closes and the scheduler drains.
//!
//! A record is open until it is closed as `resolved` (fixed, or it no longer happens) or
//! `drained` (handed to tracked work: an issue, a pull request or a task). Reporting it again
//! reopens it, so a fix that didn't hold comes back instead of hiding.
//!
//! The drain uses Desk's thresholds and file: `desk/_meta/friction-drain.json` in the bundle has
//! the schema of Desk's `_meta/friction-drain.json`. A drain is due when `max_open_items` records
//! are open, `min_cluster_size` open records share a component, the oldest open record is
//! `max_age_hours` old, one is `critical`, or a `medium` or worse one has sat open
//! [`UNOWNED_AFTER_HOURS`] with no fix or lane linked. Then the scheduler wakes the agent with
//! [`Backlog::drain_prompt`], unless the file sets `autonomous_drain: false`.

use ouro_core::{OsRng, random_hex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The habit id the scheduler's drain runs and keeps its receipts under (`habit:friction-drain`).
pub const DRAIN_HABIT_ID: &str = "friction-drain";
/// Least time between two drains the scheduler starts, so a drain that leaves records open
/// doesn't wake the agent again every tick.
pub const DRAIN_COOLDOWN_MS: u64 = 6 * HOUR_MS;
const HOUR_MS: u64 = 3_600_000;
/// How long a `medium` or worse record may stay open, unfixed and unclaimed, before it alone
/// makes a drain due: it is breaking work now, so it shouldn't wait for a count to cross.
pub const UNOWNED_AFTER_HOURS: u64 = 2;
/// What `report_friction` answers for a `medium` or worse record.
const FIX_NOW: &str = "This is broken now. Unless it's low-grade drag, start its fix this turn \
(hand it to a coding agent or open a lane) instead of working around it. Check whether you can \
push to the repo it lives in (for example `gh api repos/<owner>/<repo> --jq .permissions.push`), \
don't assume: if you can, fix it and ship it (pull request, merge on green, release, install); if \
you can't, fix what you own (your bundle, config, skills) now and send the fix upstream as a pull \
request from a fork, or an issue with evidence and a suggested fix. Then close this record with \
resolve_friction linking it.";
const MAX_EVIDENCE: usize = 20;
/// Most open records a drain prompt lists; the rest are counted.
const MAX_PROMPT_RECORDS: usize = 40;
const MAX_PROMPT_TEXT: usize = 300;

/// How a record is closed.
const CLOSED_STATUSES: [&str; 2] = ["resolved", "drained"];

pub(crate) fn severity_rank(sev: &str) -> Option<u8> {
    match sev {
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "critical" => Some(4),
        _ => None,
    }
}

pub(crate) fn canonical_fingerprint(
    provided: Option<&str>,
    component: &str,
    symptom: &str,
) -> String {
    if let Some(raw) = provided.map(str::trim).filter(|s| !s.is_empty()) {
        let clean: String = raw
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .take(56)
            .collect();
        let trimmed = clean.trim_matches(['-', '_', '.']).to_string();
        if !trimmed.is_empty() && trimmed == raw.to_ascii_lowercase() && raw.len() <= 56 {
            return trimmed;
        }
        let hash = Sha256::digest(raw.as_bytes());
        let suffix: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
        if trimmed.is_empty() {
            return format!("fp-{suffix}");
        }
        return format!("{trimmed}-{suffix}");
    }
    let norm_component = component.trim().to_ascii_lowercase();
    let norm_symptom: String = symptom
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let digest = Sha256::digest(format!("{norm_component}\0{norm_symptom}").as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("fp-{hex}")
}

fn friction_dir(bundle_root: &Path) -> PathBuf {
    bundle_root.join("desk").join("_friction")
}

fn status_of(entry: &Value) -> &str {
    entry["status"].as_str().unwrap_or("open")
}

fn is_open(entry: &Value) -> bool {
    !CLOSED_STATUSES.contains(&status_of(entry))
}

fn write_entry(dir: &Path, file_name: &str, entry: &Value) -> Result<(), String> {
    let pretty = format!(
        "{}\n",
        serde_json::to_string_pretty(entry).map_err(|e| e.to_string())?
    );
    let tmp = dir.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        random_hex(&OsRng, 4)
    ));
    std::fs::write(&tmp, pretty.as_bytes())
        .map_err(|e| format!("failed writing friction entry: {e}"))?;
    std::fs::rename(&tmp, dir.join(file_name))
        .map_err(|e| format!("failed committing friction entry: {e}"))
}

/// One `report_friction` call, its text already scrubbed of secrets.
pub(crate) struct Report {
    pub component: String,
    pub severity: String,
    pub symptom: String,
    pub fingerprint: Option<String>,
    pub evidence: Option<String>,
    pub suggested_fix: Option<String>,
}

/// Writes `report` as a new record, or merges it into the record with its fingerprint: one more
/// occurrence, the higher severity, its evidence added. A closed record reported again reopens,
/// keeping how it was closed as `previous_resolution`.
pub(crate) fn record(
    bundle_root: &Path,
    report: Report,
    session_id: &str,
    now_ms: u64,
) -> Result<Value, String> {
    let fingerprint = canonical_fingerprint(
        report.fingerprint.as_deref(),
        &report.component,
        &report.symptom,
    );
    let dir = friction_dir(bundle_root);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create desk/_friction: {e}"))?;
    let file_name = format!("{fingerprint}.json");
    let existing = std::fs::read_to_string(dir.join(&file_name))
        .ok()
        .and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok());

    let (entry, deduplicated, reopened) = if let Some(mut existing) = existing {
        let occurrences = existing
            .get("occurrences")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .saturating_add(1);
        let old_sev = existing.get("severity").and_then(Value::as_str);
        if severity_rank(&report.severity) >= old_sev.and_then(severity_rank) {
            existing.insert("severity".into(), json!(report.severity));
        }
        let mut evidence: Vec<String> = existing
            .get("evidence")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(ev) = report.evidence
            && !evidence.contains(&ev)
        {
            if evidence.len() >= MAX_EVIDENCE {
                evidence.remove(0);
            }
            evidence.push(ev);
        }
        existing.insert("occurrences".into(), json!(occurrences));
        existing.insert("last_seen_ms".into(), json!(now_ms));
        existing.insert("last_session_id".into(), json!(session_id));
        existing.insert("evidence".into(), json!(evidence));
        if let Some(fix) = report.suggested_fix {
            existing.insert("suggested_fix".into(), json!(fix));
        }
        let status = existing.get("status").and_then(Value::as_str);
        let reopened = status.is_some_and(|s| CLOSED_STATUSES.contains(&s));
        if reopened {
            let previous = json!({
                "status": existing.remove("status"),
                "resolution": existing.remove("resolution"),
                "resolved_ms": existing.remove("resolved_ms"),
            });
            existing.insert("previous_resolution".into(), previous);
            existing.insert("reopened_ms".into(), json!(now_ms));
        }
        existing.insert("status".into(), json!("open"));
        (Value::Object(existing), true, reopened)
    } else {
        let fresh = json!({
            "schema": "friction/1",
            "fingerprint": fingerprint,
            "status": "open",
            "component": report.component,
            "severity": report.severity,
            "symptom": report.symptom,
            "occurrences": 1,
            "first_seen_ms": now_ms,
            "last_seen_ms": now_ms,
            "first_session_id": session_id,
            "last_session_id": session_id,
            "evidence": report.evidence.into_iter().collect::<Vec<_>>(),
            "suggested_fix": report.suggested_fix,
        });
        (fresh, false, false)
    };
    write_entry(&dir, &file_name, &entry)?;
    let broken_now = entry["severity"].as_str().and_then(severity_rank) >= Some(2);
    Ok(json!({
        "next": broken_now.then_some(FIX_NOW),
        "recorded": true,
        "deduplicated": deduplicated,
        "reopened": reopened,
        "fingerprint": fingerprint,
        "occurrences": entry["occurrences"],
        "severity": entry["severity"],
        "path": format!("desk/_friction/{file_name}"),
    }))
}

/// Closes the records named by `fingerprints` as `status` (`resolved` or `drained`) with
/// `resolution` saying what fixed each one or where it is tracked, and returns what it closed,
/// what it couldn't find, and the backlog that remains.
pub(crate) fn close(
    bundle_root: &Path,
    fingerprints: &[String],
    status: &str,
    resolution: &str,
    now_ms: u64,
) -> Result<Value, String> {
    if !CLOSED_STATUSES.contains(&status) {
        return Err(
            "`status` must be `resolved` (fixed, or no longer happens) or `drained` \
                    (handed to an issue, pull request or task)"
                .into(),
        );
    }
    let dir = friction_dir(bundle_root);
    let mut closed = Vec::new();
    let mut missing = Vec::new();
    for fp in fingerprints {
        let valid = !fp.is_empty()
            && !fp.starts_with('.')
            && fp
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        let file_name = format!("{fp}.json");
        let entry = valid
            .then(|| std::fs::read_to_string(dir.join(&file_name)).ok())
            .flatten()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object);
        let Some(mut entry) = entry else {
            missing.push(fp.clone());
            continue;
        };
        entry["status"] = json!(status);
        entry["resolution"] = json!(resolution);
        entry["resolved_ms"] = json!(now_ms);
        write_entry(&dir, &file_name, &entry)?;
        closed.push(fp.clone());
    }
    let backlog = Backlog::scan(bundle_root, now_ms);
    Ok(json!({
        "closed": closed,
        "status": status,
        "missing": missing,
        "backlog": backlog.summary(),
    }))
}

/// Desk's drain thresholds, read from the bundle's `desk/_meta/friction-drain.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainConfig {
    /// Whether the scheduler wakes the agent when a drain is due. Defaults to on: the bundle is
    /// the agent's own desk, so its owner turns it off with `"autonomous_drain": false`.
    pub autonomous_drain: bool,
    pub min_cluster_size: u64,
    pub max_open_items: u64,
    pub max_age_hours: u64,
}

impl Default for DrainConfig {
    /// Desk's `DEFAULT_DRAIN_THRESHOLDS`.
    fn default() -> Self {
        Self {
            autonomous_drain: true,
            min_cluster_size: 3,
            max_open_items: 8,
            max_age_hours: 72,
        }
    }
}

impl DrainConfig {
    /// Reads the file as Desk does: a missing, unreadable or out-of-range value takes the default.
    pub fn read(bundle_root: &Path) -> Self {
        let raw = std::fs::read_to_string(bundle_root.join("desk/_meta/friction-drain.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or(Value::Null);
        let d = Self::default();
        let int = |key: &str, fallback: u64, max: u64| {
            raw.get(key)
                .and_then(Value::as_u64)
                .filter(|v| (1..=max).contains(v))
                .unwrap_or(fallback)
        };
        Self {
            autonomous_drain: raw
                .get("autonomous_drain")
                .and_then(Value::as_bool)
                .unwrap_or(d.autonomous_drain),
            min_cluster_size: int("min_cluster_size", d.min_cluster_size, 100),
            max_open_items: int("max_open_items", d.max_open_items, 1000),
            max_age_hours: int("max_age_hours", d.max_age_hours, 24 * 365),
        }
    }
}

/// The open records in `desk/_friction/`, oldest first, and why a drain is due, if it is.
#[derive(Debug, Clone)]
pub struct Backlog {
    pub config: DrainConfig,
    pub open: Vec<Value>,
    pub closed: usize,
    /// Each threshold crossed; empty when no drain is due.
    pub reasons: Vec<String>,
}

impl Backlog {
    pub fn scan(bundle_root: &Path, now_ms: u64) -> Self {
        let config = DrainConfig::read(bundle_root);
        let mut open = Vec::new();
        let mut closed = 0;
        let entries = std::fs::read_dir(friction_dir(bundle_root))
            .into_iter()
            .flatten()
            .flatten();
        for dirent in entries {
            let name = dirent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Some(entry) = std::fs::read_to_string(dirent.path())
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(Value::is_object)
            else {
                continue;
            };
            if is_open(&entry) {
                open.push(entry);
            } else {
                closed += 1;
            }
        }
        open.sort_by_key(|e| {
            (
                e["first_seen_ms"].as_u64().unwrap_or(0),
                e["fingerprint"].as_str().unwrap_or("").to_string(),
            )
        });

        let mut reasons = Vec::new();
        let total = open.len() as u64;
        if total >= config.max_open_items {
            reasons.push(format!(
                "{total} records are open (drain at {})",
                config.max_open_items
            ));
        }
        let mut clusters: BTreeMap<&str, u64> = BTreeMap::new();
        for e in &open {
            *clusters
                .entry(e["component"].as_str().unwrap_or("unknown"))
                .or_default() += 1;
        }
        for (component, count) in clusters {
            if count >= config.min_cluster_size {
                reasons.push(format!(
                    "{count} open records share `{component}` (drain at {})",
                    config.min_cluster_size
                ));
            }
        }
        if let Some(oldest) = open.first() {
            let age_hours =
                now_ms.saturating_sub(oldest["first_seen_ms"].as_u64().unwrap_or(now_ms)) / HOUR_MS;
            if age_hours >= config.max_age_hours {
                reasons.push(format!(
                    "the oldest open record is {age_hours}h old (drain at {}h)",
                    config.max_age_hours
                ));
            }
        }
        let unowned = open
            .iter()
            .filter(|e| e["severity"].as_str().and_then(severity_rank) >= Some(2))
            .filter(|e| {
                let opened = e["reopened_ms"].as_u64().or(e["first_seen_ms"].as_u64());
                now_ms.saturating_sub(opened.unwrap_or(now_ms)) >= UNOWNED_AFTER_HOURS * HOUR_MS
            })
            .count();
        if unowned > 0 {
            reasons.push(format!(
                "{unowned} medium-or-worse records have been open {UNOWNED_AFTER_HOURS}h+ with no \
                 fix or lane linked"
            ));
        }
        for e in &open {
            if e["severity"].as_str() == Some("critical") {
                reasons.push(format!(
                    "`{}` is critical",
                    e["fingerprint"].as_str().unwrap_or("?")
                ));
            }
        }
        Self {
            config,
            open,
            closed,
            reasons,
        }
    }

    pub fn drain_due(&self) -> bool {
        !self.reasons.is_empty()
    }

    /// The backlog in brief, for `sense_status` and `resolve_friction`.
    pub fn summary(&self) -> Value {
        json!({
            "open": self.open.len(),
            "closed": self.closed,
            "drain_due": self.drain_due(),
            "reasons": self.reasons,
            "autonomous_drain": self.config.autonomous_drain,
            "thresholds": {
                "min_cluster_size": self.config.min_cluster_size,
                "max_open_items": self.config.max_open_items,
                "max_age_hours": self.config.max_age_hours,
            },
        })
    }

    /// The turn the scheduler wakes the agent with when a drain is due.
    pub fn drain_prompt(&self, now_ms: u64) -> String {
        let mut out = format!(
            "[Habit: Friction drain (id: {DRAIN_HABIT_ID})]\n\
             Triggered at (UTC): {}\n\
             Why now: {}.\n\n\
             {} friction records are open in `desk/_friction/`. Work through every one:\n\
             - Already fixed, or it no longer happens: close it with `resolve_friction` as \
             `resolved`, naming the fix.\n\
             - A real bug: start the fix now (a coding agent or a lane), then close it as \
             `drained` with the link. Check whether you can push to its repo (for example `gh api \
             repos/<owner>/<repo> --jq .permissions.push`), don't assume: if you can, ship it \
             (pull request, merge on green, release, install); if you can't, fix what you own \
             now and send the fix upstream (a pull request from a fork, or an issue with evidence \
             and a suggested fix). Never park it silently.\n\
             - Bigger than one fix: open tracked work (an issue or a desk task), then close it \
             as `drained` with the link.\n\
             - Only your owner can do it: don't park it. Give it to an agent for good (its own \
             account, its own 2FA seed in the vault), or send your owner the phone-sized version \
             now (one link, one tap, one code), then close it as `drained` naming that ask. \
             Never assume they can't do it from where they are.\n\
             Close records that share a root cause in one call. A record reported again \
             reopens on its own.\n\nOpen records, oldest first:\n",
            ouro_arc::format_iso8601_utc(now_ms),
            self.reasons.join("; "),
            self.open.len(),
        );
        for e in self.open.iter().take(MAX_PROMPT_RECORDS) {
            let first_seen = e["first_seen_ms"].as_u64().unwrap_or(now_ms);
            out.push_str(&format!(
                "- `{}` [{}, {}, seen {}x, first {}]: {}\n",
                e["fingerprint"].as_str().unwrap_or("?"),
                e["component"].as_str().unwrap_or("unknown"),
                e["severity"].as_str().unwrap_or("?"),
                e["occurrences"].as_u64().unwrap_or(1),
                age(now_ms.saturating_sub(first_seen)),
                clip(e["symptom"].as_str().unwrap_or("")),
            ));
            if let Some(fix) = e["suggested_fix"].as_str() {
                out.push_str(&format!("  Suggested fix: {}\n", clip(fix)));
            }
            if let Some(prev) = e["previous_resolution"]["resolution"].as_str() {
                out.push_str(&format!("  Reopened; it was closed as: {}\n", clip(prev)));
            }
        }
        if self.open.len() > MAX_PROMPT_RECORDS {
            out.push_str(&format!(
                "…and {} more in `desk/_friction/`.\n",
                self.open.len() - MAX_PROMPT_RECORDS
            ));
        }
        out
    }
}

fn age(ms: u64) -> String {
    let hours = ms / HOUR_MS;
    if hours < 48 {
        format!("{hours}h ago")
    } else {
        format!("{}d ago", hours / 24)
    }
}

fn clip(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_PROMPT_TEXT {
        return flat;
    }
    let cut: String = flat.chars().take(MAX_PROMPT_TEXT).collect();
    format!("{cut}…")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const H: u64 = HOUR_MS;

    fn report(component: &str, severity: &str, symptom: &str) -> Report {
        Report {
            component: component.into(),
            severity: severity.into(),
            symptom: symptom.into(),
            fingerprint: None,
            evidence: None,
            suggested_fix: None,
        }
    }

    fn with_fp(mut r: Report, fp: &str) -> Report {
        r.fingerprint = Some(fp.into());
        r
    }

    fn read(root: &Path, fp: &str) -> Value {
        let text = std::fs::read_to_string(friction_dir(root).join(format!("{fp}.json"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write_raw(root: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(friction_dir(root)).unwrap();
        std::fs::write(friction_dir(root).join(name), text).unwrap();
    }

    fn write_config(root: &Path, text: &str) {
        std::fs::create_dir_all(root.join("desk/_meta")).unwrap();
        std::fs::write(root.join("desk/_meta/friction-drain.json"), text).unwrap();
    }

    #[test]
    fn fingerprints_are_kept_when_clean_and_hashed_otherwise() {
        assert_eq!(canonical_fingerprint(Some("a-b.c_d"), "x", "y"), "a-b.c_d");
        assert!(canonical_fingerprint(Some("A B"), "x", "y").starts_with("a-b-"));
        assert!(canonical_fingerprint(Some("!!!"), "x", "y").starts_with("fp-"));
        assert_eq!(
            canonical_fingerprint(None, " Sense:X ", "it   broke"),
            canonical_fingerprint(Some("  "), "sense:x", "it broke"),
        );
        assert_eq!(severity_rank("critical"), Some(4));
        assert_eq!(severity_rank("bogus"), None);
    }

    #[test]
    fn record_writes_then_merges_and_reopens_a_closed_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut first = with_fp(report("sense:x", "high", "broke"), "fp1");
        first.evidence = Some("e0".into());
        let out = record(root, first, "s1", 1_000).unwrap();
        assert_eq!(out["deduplicated"], false);
        assert_eq!(out["reopened"], false);
        assert_eq!(out["path"], "desk/_friction/fp1.json");
        assert_eq!(read(root, "fp1")["status"], "open");

        // Lower severity keeps the higher one; repeated evidence isn't added twice; a fix
        // suggestion replaces the old one.
        let mut again = with_fp(report("sense:x", "low", "broke"), "fp1");
        again.evidence = Some("e0".into());
        again.suggested_fix = Some("restart".into());
        let out = record(root, again, "s2", 2_000).unwrap();
        assert_eq!(out["deduplicated"], true);
        assert_eq!(out["severity"], "high");
        let entry = read(root, "fp1");
        assert_eq!(entry["occurrences"], 2);
        assert_eq!(entry["evidence"], json!(["e0"]));
        assert_eq!(entry["suggested_fix"], "restart");
        assert_eq!(entry["last_session_id"], "s2");

        // Evidence keeps the newest MAX_EVIDENCE pointers.
        for i in 1..=MAX_EVIDENCE {
            let mut r = with_fp(report("sense:x", "critical", "broke"), "fp1");
            r.evidence = Some(format!("e{i}"));
            record(root, r, "s3", 3_000).unwrap();
        }
        let entry = read(root, "fp1");
        assert_eq!(entry["severity"], "critical");
        let ev = entry["evidence"].as_array().unwrap();
        assert_eq!(ev.len(), MAX_EVIDENCE);
        assert_eq!(ev[0], "e1");

        // Closed, then reported again: open, with how it was closed kept.
        close(root, &["fp1".into()], "resolved", "fixed in #1", 4_000).unwrap();
        let out = record(
            root,
            with_fp(report("sense:x", "low", "broke"), "fp1"),
            "s4",
            5_000,
        )
        .unwrap();
        assert_eq!(out["reopened"], true);
        let entry = read(root, "fp1");
        assert_eq!(entry["status"], "open");
        assert_eq!(entry["reopened_ms"], 5_000);
        assert_eq!(entry["previous_resolution"]["status"], "resolved");
        assert_eq!(entry["previous_resolution"]["resolution"], "fixed in #1");
        assert_eq!(entry["previous_resolution"]["resolved_ms"], 4_000);
        assert!(entry.get("resolution").is_none());
    }

    #[test]
    fn record_treats_a_legacy_record_without_status_as_open_and_survives_odd_fields() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_raw(
            root,
            "old.json",
            r#"{"fingerprint":"old","severity":"weird","evidence":"not-a-list"}"#,
        );
        let out = record(root, with_fp(report("c", "low", "s"), "old"), "s", 9).unwrap();
        assert_eq!(out["reopened"], false);
        assert_eq!(out["severity"], "low");
        let entry = read(root, "old");
        assert_eq!(entry["status"], "open");
        assert_eq!(entry["occurrences"], 2);

        // A corrupt record is replaced by a fresh one.
        write_raw(root, "bad.json", "{not json");
        let out = record(root, with_fp(report("c", "low", "s"), "bad"), "s", 9).unwrap();
        assert_eq!(out["deduplicated"], false);
    }

    #[test]
    fn record_reports_an_unwritable_queue() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("desk")).unwrap();
        std::fs::write(dir.path().join("desk/_friction"), "a file, not a dir").unwrap();
        let err = record(dir.path(), report("c", "low", "s"), "s", 1).unwrap_err();
        assert!(err.contains("cannot create desk/_friction"), "{err}");
    }

    #[test]
    fn write_entry_reports_write_and_rename_failures() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let err = write_entry(&missing, "x.json", &json!({})).unwrap_err();
        assert!(err.contains("failed writing"), "{err}");
        std::fs::create_dir_all(dir.path().join("x.json/inner")).unwrap();
        let err = write_entry(dir.path(), "x.json", &json!({})).unwrap_err();
        assert!(err.contains("failed committing"), "{err}");
    }

    #[test]
    fn close_marks_records_and_reports_missing_and_invalid_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, with_fp(report("c", "low", "a"), "a"), "s", 1).unwrap();
        record(root, with_fp(report("c", "low", "b"), "b"), "s", 1).unwrap();
        write_raw(root, "corrupt.json", "[]");
        let err = close(root, &["a".into()], "done", "x", 2).unwrap_err();
        assert!(err.contains("`resolved`"), "{err}");

        let out = close(
            root,
            &[
                "a".into(),
                "b".into(),
                "ghost".into(),
                "../a".into(),
                ".a".into(),
                String::new(),
                "corrupt".into(),
            ],
            "drained",
            "https://github.com/o/r/issues/1",
            3,
        )
        .unwrap();
        assert_eq!(out["closed"], json!(["a", "b"]));
        assert_eq!(out["status"], "drained");
        assert_eq!(
            out["missing"],
            json!(["ghost", "../a", ".a", "", "corrupt"])
        );
        assert_eq!(out["backlog"]["open"], 0);
        assert_eq!(out["backlog"]["closed"], 2);
        let a = read(root, "a");
        assert_eq!(a["status"], "drained");
        assert_eq!(a["resolution"], "https://github.com/o/r/issues/1");
        assert_eq!(a["resolved_ms"], 3);
    }

    #[cfg(unix)]
    #[test]
    fn close_reports_a_failed_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, with_fp(report("c", "low", "a"), "a"), "s", 1).unwrap();
        // A read-only queue directory makes the write fail.
        let fdir = friction_dir(root);
        std::fs::set_permissions(&fdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = close(root, &["a".into()], "resolved", "fixed", 2);
        std::fs::set_permissions(&fdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.unwrap_err().contains("failed writing"));
    }

    #[test]
    fn drain_config_reads_desk_schema_and_falls_back_per_field() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(DrainConfig::read(root), DrainConfig::default());
        write_config(
            root,
            r#"{"autonomous_drain": false, "min_cluster_size": 2, "max_open_items": 0, "max_age_hours": "x"}"#,
        );
        let cfg = DrainConfig::read(root);
        assert!(!cfg.autonomous_drain);
        assert_eq!(cfg.min_cluster_size, 2);
        assert_eq!(cfg.max_open_items, 8);
        assert_eq!(cfg.max_age_hours, 72);
        write_config(root, "not json");
        assert_eq!(DrainConfig::read(root), DrainConfig::default());
    }

    #[test]
    fn backlog_is_quiet_below_every_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!Backlog::scan(root, 0).drain_due());
        record(root, with_fp(report("a", "low", "x"), "one"), "s", 0).unwrap();
        record(root, with_fp(report("b", "high", "x"), "two"), "s", 70 * H).unwrap();
        let backlog = Backlog::scan(root, 71 * H);
        assert!(!backlog.drain_due(), "{:?}", backlog.reasons);
        assert_eq!(backlog.summary()["open"], 2);
        assert_eq!(backlog.summary()["drain_due"], false);
    }

    #[test]
    fn backlog_names_each_threshold_it_crosses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..8 {
            let component = if i < 3 { "sense:imessage" } else { "misc" };
            let component = if i >= 6 {
                format!("solo-{i}")
            } else {
                component.into()
            };
            let severity = if i == 7 { "critical" } else { "medium" };
            record(
                root,
                with_fp(report(&component, severity, "x"), &format!("fp{i}")),
                "s",
                i * H,
            )
            .unwrap();
        }
        // Skipped: dotfiles, non-JSON files, unparseable and non-object records.
        write_raw(root, ".fp9.json.tmp.1.ab", "{}");
        write_raw(root, "notes.md", "hi");
        write_raw(root, "broken.json", "{");
        write_raw(root, "array.json", "[]");
        let backlog = Backlog::scan(root, 72 * H);
        assert_eq!(backlog.open.len(), 8);
        assert_eq!(backlog.open[0]["fingerprint"], "fp0");
        assert_eq!(
            backlog.reasons,
            vec![
                "8 records are open (drain at 8)".to_string(),
                "3 open records share `misc` (drain at 3)".to_string(),
                "3 open records share `sense:imessage` (drain at 3)".to_string(),
                "the oldest open record is 72h old (drain at 72h)".to_string(),
                "8 medium-or-worse records have been open 2h+ with no fix or lane linked"
                    .to_string(),
                "`fp7` is critical".to_string(),
            ]
        );
        assert!(backlog.drain_due());

        // Closed records stop counting.
        let all: Vec<String> = (0..8).map(|i| format!("fp{i}")).collect();
        close(root, &all, "resolved", "fixed", 73 * H).unwrap();
        let backlog = Backlog::scan(root, 73 * H);
        assert_eq!(backlog.open.len(), 0);
        assert_eq!(backlog.closed, 8);
        assert!(!backlog.drain_due());
    }

    #[test]
    fn records_missing_fields_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_config(root, r#"{"min_cluster_size": 1}"#);
        write_raw(root, "bare.json", r#"{"severity":"critical"}"#);
        let backlog = Backlog::scan(root, 5 * H);
        assert_eq!(
            backlog.reasons,
            vec![
                "1 open records share `unknown` (drain at 1)".to_string(),
                "`?` is critical".to_string(),
            ]
        );
        let prompt = backlog.drain_prompt(5 * H);
        assert!(
            prompt.contains("- `?` [unknown, critical, seen 1x, first 0h ago]: \n"),
            "{prompt}"
        );
    }

    #[test]
    fn drain_prompt_lists_records_with_their_fixes_and_past_resolutions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut old = with_fp(
            report("sense:imessage", "high", "audio   not\ntranscribed"),
            "audio",
        );
        old.suggested_fix = Some("detect m4a".into());
        record(root, old, "s", 0).unwrap();
        close(root, &["audio".into()], "resolved", "PR #9", H).unwrap();
        record(
            root,
            with_fp(report("sense:imessage", "high", "again"), "audio"),
            "s",
            2 * H,
        )
        .unwrap();
        record(
            root,
            with_fp(report("env", "low", &"y".repeat(400)), "long"),
            "s",
            80 * H,
        )
        .unwrap();
        let backlog = Backlog::scan(root, 100 * H);
        let prompt = backlog.drain_prompt(100 * H);
        assert!(prompt.starts_with("[Habit: Friction drain (id: friction-drain)]\n"));
        assert!(prompt.contains(
            "Why now: the oldest open record is 100h old (drain at 72h); 1 medium-or-worse \
             records have been open 2h+ with no fix or lane linked."
        ));
        assert!(prompt.contains("the phone-sized version"));
        assert!(prompt.contains("2 friction records are open"));
        assert!(prompt.contains("`resolve_friction`"));
        assert!(
            prompt.contains(
                "- `audio` [sense:imessage, high, seen 2x, first 4d ago]: audio not transcribed\n"
            ),
            "{prompt}"
        );
        assert!(prompt.contains("  Suggested fix: detect m4a\n"));
        assert!(prompt.contains("  Reopened; it was closed as: PR #9\n"));
        assert!(prompt.contains(&format!(
            "first 20h ago]: {}…\n",
            "y".repeat(MAX_PROMPT_TEXT)
        )));
        assert!(!prompt.contains("…and"));
    }

    #[test]
    fn a_medium_record_left_unowned_for_two_hours_makes_a_drain_due() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(
            root,
            with_fp(report("tool:web", "low", "x"), "drag"),
            "s",
            0,
        )
        .unwrap();
        record(
            root,
            with_fp(report("tool:web", "medium", "x"), "web"),
            "s",
            0,
        )
        .unwrap();
        assert!(!Backlog::scan(root, 2 * H - 1).drain_due());
        assert_eq!(
            Backlog::scan(root, 2 * H).reasons,
            vec!["1 medium-or-worse records have been open 2h+ with no fix or lane linked"]
        );

        // A reopened record counts from when it came back, and a drained one not at all.
        close(
            root,
            &["web".into()],
            "drained",
            "https://github.com/o/r/pull/1",
            3 * H,
        )
        .unwrap();
        assert!(!Backlog::scan(root, 9 * H).drain_due());
        record(
            root,
            with_fp(report("tool:web", "medium", "x"), "web"),
            "s",
            10 * H,
        )
        .unwrap();
        assert!(!Backlog::scan(root, 11 * H).drain_due());
        assert!(Backlog::scan(root, 12 * H).drain_due());
    }

    #[test]
    fn record_tells_the_agent_to_fix_medium_or_worse_now() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let low = record(root, with_fp(report("c", "low", "s"), "a"), "s", 1).unwrap();
        assert!(low["next"].is_null());
        // A low report merged into a medium record is still broken now.
        record(root, with_fp(report("c", "medium", "s"), "a"), "s", 2).unwrap();
        let again = record(root, with_fp(report("c", "low", "s"), "a"), "s", 3).unwrap();
        assert_eq!(again["next"], FIX_NOW);
        assert!(FIX_NOW.contains("start its fix this turn"));
    }

    #[test]
    fn drain_prompt_counts_records_past_its_list() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..(MAX_PROMPT_RECORDS + 2) {
            record(
                root,
                with_fp(report(&format!("c{i}"), "low", "x"), &format!("f{i:03}")),
                "s",
                0,
            )
            .unwrap();
        }
        let prompt = Backlog::scan(root, 0).drain_prompt(0);
        assert_eq!(prompt.matches("\n- `f").count(), MAX_PROMPT_RECORDS);
        assert!(prompt.contains("…and 2 more in `desk/_friction/`.\n"));
    }
}
