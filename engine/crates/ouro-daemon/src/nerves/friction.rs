//! The bundle's friction queue: `desk/_friction/<fingerprint>.json` records that
//! `report_friction` writes and `resolve_friction` closes.
//!
//! A record is open until it is closed as `resolved` (fixed, or it no longer happens) or
//! `drained` (handed to tracked work: an issue, a pull request or a task). Reporting it again
//! reopens it, so a fix that didn't hold comes back instead of hiding.

use ouro_core::{OsRng, random_hex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const MAX_EVIDENCE: usize = 20;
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
            existing.insert("previous_occurrences".into(), json!(occurrences - 1));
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
    Ok(json!({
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
    let backlog = Backlog::scan(bundle_root);
    Ok(json!({
        "closed": closed,
        "status": status,
        "missing": missing,
        "backlog": backlog.summary(),
    }))
}

/// The records in `desk/_friction/`: the open ones, oldest first, and how many are closed.
#[derive(Debug, Clone)]
pub struct Backlog {
    pub open: Vec<Value>,
    pub closed: usize,
}

impl Backlog {
    pub fn scan(bundle_root: &Path) -> Self {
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
        Self { open, closed }
    }

    /// The backlog in brief, for `sense_status` and `resolve_friction`.
    pub fn summary(&self) -> Value {
        json!({"open": self.open.len(), "closed": self.closed})
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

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
        assert_eq!(entry["previous_occurrences"], (MAX_EVIDENCE + 2) as u64);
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
    fn backlog_lists_open_records_oldest_first_and_counts_closed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            Backlog::scan(root).summary(),
            json!({"open": 0, "closed": 0})
        );
        record(root, with_fp(report("a", "low", "x"), "late"), "s", 20).unwrap();
        record(root, with_fp(report("b", "high", "y"), "early"), "s", 10).unwrap();
        record(root, with_fp(report("c", "low", "z"), "done"), "s", 5).unwrap();
        close(root, &["done".into()], "resolved", "fixed", 30).unwrap();
        write_raw(root, "junk.json", "not json");
        let backlog = Backlog::scan(root);
        let order: Vec<_> = backlog
            .open
            .iter()
            .map(|e| e["fingerprint"].clone())
            .collect();
        assert_eq!(order, [json!("early"), json!("late")]);
        assert_eq!(backlog.summary(), json!({"open": 2, "closed": 1}));
    }
}
