//! Evidence from the machine keeping a watch. Reading it never runs the monitor.

use ouro_arc::{ArcStore, JobMonitor, JobStatus, WakeOn, format_iso8601_utc};
use ouro_hands::jobs::{JobGroups, JobProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Waiting,
    Checked,
    /// It has finished looking, and its last wake hasn't run yet.
    Waking,
    Paused,
    Frozen,
    Missing,
    Unreadable,
    /// Also a state from a newer build: one word must not make its machine's whole note unreadable.
    #[default]
    #[serde(other)]
    Unknown,
}

/// A source this build doesn't know is none, for the same reason.
fn known_source<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<WakeOn>, D::Error> {
    let source = Value::deserialize(from)?;
    Ok(serde_json::from_value(source).unwrap_or_default())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Observation {
    state: State,
    /// A wake it fired hasn't been dealt with, or a matching line its job printed will wake the
    /// agent before its expiry does. It covers its work even if its job is over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wake_due: bool,
    /// Such a wake comes even if no scan runs before the expiry. Only the machine that keeps the
    /// watch asks: its note leaves the expiry out then.
    #[serde(skip)]
    wake_outlives_expiry: bool,
    /// Its job ended by itself, has no record or waits to be resumed, or its end is yet to be told:
    /// the next scan wakes the agent or starts the job again, so it covers its work until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    next_scan_acts: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unread_output_unknown: bool,
    #[serde(
        default,
        deserialize_with = "known_source",
        skip_serializing_if = "Option::is_none"
    )]
    source: Option<WakeOn>,
    last_scan_ms: Option<u64>,
    /// Its command couldn't be started again, and this is when that's tried next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_start_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_seen_stopped_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_event_seen_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay_checked_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay_failed_ms: Option<u64>,
}

impl Observation {
    pub(crate) fn here(
        arc: &ArcStore,
        groups: &JobGroups,
        id: &str,
        m: &JobMonitor,
        now_ms: u64,
    ) -> Self {
        let mut result = Self {
            source: Some(m.wake_on),
            wake_due: m.wake.is_some() || !m.matched.is_empty(),
            wake_outlives_expiry: m.wake.is_some() || !m.matched.is_empty(),
            last_scan_ms: arc.last_monitor_scan(id).or(m.last_scan_ms),
            ..Self::default()
        };
        if m.paused_from.is_some() {
            result.state = State::Paused;
            result.wake_due = false;
            result.last_event_seen_ms = m.last_event_seen_ms;
            return result;
        }
        if m.wake.as_ref().is_some_and(|w| w.last) {
            result.state = State::Waking;
            result.last_event_seen_ms = m.last_event_seen_ms;
            return result;
        }
        let scanned = if m.scan_failed {
            State::Unreadable
        } else if result.last_scan_ms.is_some() {
            State::Checked
        } else {
            State::Waiting
        };
        if m.wake_on == WakeOn::Event {
            result.state = scanned;
            result.last_event_seen_ms = m.last_event_seen_ms;
            if let Ok(Some(record)) =
                arc.get_record(crate::senses::events::KIND_EVENT_RELAY, "cursor")
            {
                result.relay_checked_ms = record.body["at_ms"].as_u64();
                result.relay_failed_ms = record.body["failing"]["tried_ms"].as_u64();
            }
        } else {
            // Lines an earlier run had printed too are told after the debounce, unless the expiry
            // comes first, or at once when somebody stopped the job.
            let mut repeats = !m.repeats.is_empty();
            let mut stopped_by_hand = false;
            // Then it was stopped for that, and only matching lines still wake the agent.
            let expired = m.ended.as_ref().is_some_and(|e| e.reason == "expired");
            let process = match arc.get_job(&m.job_id) {
                Ok(Some(job)) if !arc.elsewhere()(job.machine_id.as_deref()) => {
                    let process = groups.observe(&job);
                    let missing = process == JobProcess::Missing;
                    let killed = job.status == JobStatus::Killed;
                    // One stopped by hand or by a pause tells only a line it had printed.
                    result.next_scan_acts = missing && !expired && (!killed || m.resume_job);
                    stopped_by_hand = missing && !expired && killed && !m.resume_job;
                    let over = matches!(process, JobProcess::Missing | JobProcess::Frozen)
                        || now_ms >= m.expires_at_ms;
                    let told = result.next_scan_acts && !m.resume_job;
                    if over && !told && m.wake_on == WakeOn::Line {
                        let unread = super::unread(m, &job);
                        result.wake_due |= unread.news;
                        result.wake_outlives_expiry |= unread.news;
                        repeats |= unread.repeats;
                        result.unread_output_unknown = unread.unknown && !result.wake_due;
                        result.wake_outlives_expiry |= result.unread_output_unknown;
                    }
                    process
                }
                Ok(None) => {
                    result.next_scan_acts = !expired;
                    JobProcess::Missing
                }
                _ => JobProcess::Unknown,
            };
            if repeats && !result.wake_due {
                let since = m.matched_since_ms.unwrap_or(now_ms);
                let told_at = since.saturating_add(m.debounce_ms).max(now_ms);
                result.wake_due = stopped_by_hand || told_at < m.expires_at_ms;
                // The command starts again only after they're told, which they won't be.
                result.next_scan_acts &= result.wake_due || !m.resume_job;
                result.wake_outlives_expiry = stopped_by_hand;
            }
            // Whatever became of its job, as when a command couldn't be started again on resume.
            result.next_scan_acts |= m
                .ended
                .as_ref()
                .is_some_and(|e| !matches!(e.reason.as_str(), "stopped" | "expired"));
            result.state = match process {
                JobProcess::Frozen => {
                    result.first_seen_stopped_ms = m.first_seen_stopped_ms;
                    State::Frozen
                }
                JobProcess::Missing => {
                    result.next_start_ms = m.next_start_ms.filter(|_| result.next_scan_acts);
                    State::Missing
                }
                JobProcess::Unknown => State::Unknown,
                JobProcess::Running => scanned,
            };
            if result.unread_output_unknown {
                result.state = State::Unknown;
            }
        }
        result
    }

    pub(crate) fn status(self) -> &'static str {
        match self.state {
            State::Paused => ouro_arc::TASK_PAUSED,
            State::Frozen => "frozen",
            State::Missing => "missing",
            State::Unknown | State::Unreadable => "unknown",
            State::Waiting | State::Checked | State::Waking => "watching",
        }
    }

    /// Its job can't look any more.
    fn job_stopped(self) -> bool {
        matches!(self.state, State::Frozen | State::Missing)
    }

    /// It has stopped looking and won't act again without somebody, so it covers nothing.
    pub(crate) fn stopped(self) -> bool {
        self.job_stopped() && !self.wake_due && !self.next_scan_acts
    }

    /// The scan that finds the expiry passed still tells a match, an exit or a crash. Without
    /// a match, a job that waits to be resumed only expires.
    pub(super) fn wakes_after_expiry(self, m: &JobMonitor) -> bool {
        self.wake_outlives_expiry || (self.next_scan_acts && !m.resume_job)
    }

    pub(crate) fn wake_due(self) -> bool {
        self.wake_due
    }

    pub(crate) fn fields(self) -> Value {
        let mut fields = json!(self);
        if matches!(self.source, Some(WakeOn::Line | WakeOn::Exit)) {
            fields["script_check"] = json!("unknown");
        }
        fields
    }

    pub(crate) fn words(self) -> String {
        let mut parts = Vec::new();
        match self.state {
            State::Paused => parts.push("paused".into()),
            State::Frozen => {
                let since = self.first_seen_stopped_ms.map_or_else(
                    || "first stop time unknown".into(),
                    |at| format!("first seen stopped {}", format_iso8601_utc(at)),
                );
                parts.push(format!("not looking: job frozen, {since}"));
            }
            State::Missing if self.next_start_ms.is_some() => parts.push(format!(
                "not looking: its command couldn't be started, next try {}",
                format_iso8601_utc(self.next_start_ms.unwrap_or_default())
            )),
            State::Missing if self.next_scan_acts && !self.wake_due => {
                parts.push("not looking: job gone, which the next scan deals with".into());
            }
            State::Missing => parts.push("not looking: job gone".into()),
            State::Unknown => parts.push("watch state unknown".into()),
            State::Unreadable => parts.push("could not check".into()),
            State::Waiting | State::Checked | State::Waking => {}
        }
        let what = match self.source {
            Some(WakeOn::Exit) => "exit",
            Some(WakeOn::Line) => "output",
            Some(WakeOn::Event) => "event log",
            None => "watch",
        };
        parts.push(self.last_scan_ms.map_or_else(
            || "no scan recorded".into(),
            |at| format!("{what} checked {}", format_iso8601_utc(at)),
        ));
        if self.unread_output_unknown {
            parts.push("unread output unknown; next scans may find a match".into());
        }
        if self.source == Some(WakeOn::Event) {
            parts.push(self.last_event_seen_ms.map_or_else(
                || "no events seen yet".into(),
                |at| format!("last event seen {} (any source)", format_iso8601_utc(at)),
            ));
            if let Some(at) = self.relay_checked_ms {
                parts.push(format!("relay answered {}", format_iso8601_utc(at)));
            }
            if let Some(at) = self.relay_failed_ms {
                parts.push(format!("relay pull failed {}", format_iso8601_utc(at)));
            }
        } else if self.source.is_some() && !self.job_stopped() && self.state != State::Waking {
            parts.push("script check unknown".into());
        }
        parts.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_beyond_one_read_stays_unknown_until_the_scanner_reaches_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let log = dir.path().join("output.log");
        let mut bytes = vec![b'x'; super::super::MAX_READ_BYTES as usize];
        bytes.extend_from_slice(b"\nnews\n");
        std::fs::write(&log, bytes).unwrap();
        arc.register_job(&ouro_arc::NewJob {
            job_id: "job".into(),
            pid: 1,
            pgid: None,
            start_time_ns: 1,
            start_unix_us: None,
            command: String::new(),
            sandbox_profile: String::new(),
            log_path: log.to_string_lossy().into(),
            source: ouro_arc::Source::default(),
        })
        .unwrap();
        arc.set_job_status("job", 1, JobStatus::Killed, None)
            .unwrap();
        let mut monitor: JobMonitor = serde_json::from_value(json!({
            "job_id":"job", "command":"", "cwd":"", "wake_on":"line",
            "pattern":"^news", "expires_at_ms":1, "max_wakes":1
        }))
        .unwrap();
        let groups = JobGroups::default();
        let before = Observation::here(&arc, &groups, "watch", &monitor, 2);
        assert_eq!(before.status(), "unknown");
        assert!(before.words().contains("unread output unknown"));
        assert!(!before.stopped());
        assert_eq!(super::super::deadline(&monitor, before), None);
        assert_eq!(monitor.offset, 0);
        monitor.offset = super::super::MAX_READ_BYTES;
        let after = Observation::here(&arc, &groups, "watch", &monitor, 2);
        assert!(after.wake_due() && !after.unread_output_unknown);
        assert_eq!(super::super::deadline(&monitor, after), None);
    }

    #[test]
    fn a_newer_builds_words_read_as_unknown_and_keep_the_rest() {
        let newer = json!({"state":"dreaming", "source":"smell", "last_scan_ms":7});
        let read: Observation = serde_json::from_value(newer).unwrap();
        assert_eq!((read.state, read.source), (State::Unknown, None));
        assert_eq!((read.last_scan_ms, read.stopped()), (Some(7), false));
        let own = Observation {
            state: State::Frozen,
            source: Some(WakeOn::Line),
            wake_due: true,
            ..read
        };
        // Another machine reads this from a note, and a wake due there still covers its work.
        let heard: Observation = serde_json::from_value(json!(own)).unwrap();
        assert_eq!(heard, own);
        assert!(!heard.stopped());
        let over = Observation {
            wake_due: false,
            ..own
        };
        assert!(over.stopped());
    }
}
