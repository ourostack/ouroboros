//! Evidence from the machine keeping a watch. Reading it never runs the monitor.

use ouro_arc::{ArcStore, JobMonitor, WakeOn, format_iso8601_utc};
use ouro_hands::jobs::{JobGroups, JobProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    #[default]
    Unknown,
    Waiting,
    Checked,
    /// It has finished looking, and its last wake hasn't run yet.
    Waking,
    Paused,
    Frozen,
    Missing,
    Unreadable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Observation {
    state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<WakeOn>,
    last_scan_ms: Option<u64>,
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
    pub(crate) fn here(arc: &ArcStore, groups: &JobGroups, id: &str, m: &JobMonitor) -> Self {
        let mut result = Self {
            source: Some(m.wake_on),
            last_scan_ms: arc.last_monitor_scan(id).or(m.last_scan_ms),
            ..Self::default()
        };
        if m.paused_from.is_some() {
            result.state = State::Paused;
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
            let process = match arc.get_job(&m.job_id) {
                Ok(Some(job)) if !arc.elsewhere()(job.machine_id.as_deref()) => {
                    groups.observe(&job)
                }
                Ok(None) => JobProcess::Missing,
                _ => JobProcess::Unknown,
            };
            result.state = match process {
                JobProcess::Frozen => {
                    result.first_seen_stopped_ms = m.first_seen_stopped_ms;
                    State::Frozen
                }
                JobProcess::Missing => State::Missing,
                JobProcess::Unknown => State::Unknown,
                JobProcess::Running => scanned,
            };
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

    pub(crate) fn stopped(self) -> bool {
        matches!(self.state, State::Frozen | State::Missing)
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
            State::Missing => parts.push("not looking: job gone".into()),
            State::Unknown => parts.push("watch state unknown".into()),
            State::Unreadable => parts.push("could not check".into()),
            State::Waking => parts.push("last wake due".into()),
            State::Waiting | State::Checked => {}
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
        } else if self.source.is_some() && !self.stopped() && self.state != State::Waking {
            parts.push("script check unknown".into());
        }
        parts.join("; ")
    }
}
