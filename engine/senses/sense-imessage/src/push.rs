//! What this Mac can see of Apple's push transport, independently of BlueBubbles.
//! An idle socket and a silently dropped one look alike until traffic resumes.

use crate::{SendHealth, ShutdownSignal};
use ouro_sense_sdk::now_ms;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// #3791, 2026-12-27: sample at the normal catch-up cadence. Two separate increases
// within a minute filter a single burst. Provisional until measured on a spare Mac.
const PERIOD: Duration = Duration::from_secs(10);
const RETRY_WINDOW_MS: u64 = 60_000;

// Allow a missed sample, but don't reuse evidence across sleep or a stalled observer.
pub(crate) fn fresh(at: u64, now: u64) -> bool {
    now.checked_sub(at)
        .is_some_and(|age| Duration::from_millis(age) <= PERIOD * 2)
}

#[derive(Default)]
struct Flow {
    received: u64,
    retransmitted: u64,
    last_retry: Option<u64>,
    retrying: bool,
}

#[derive(Default)]
struct Watch {
    flows: HashMap<String, Flow>,
    checked: Option<u64>,
}

impl Watch {
    fn observe(&mut self, csv: Option<&str>, now: u64) -> &'static str {
        let Some(mut flows) = csv.and_then(push_flows) else {
            *self = Self::default();
            return "unavailable";
        };
        let mut receiving = false;
        if self.checked.is_some_and(|at| fresh(at, now)) {
            for (key, flow) in &mut flows {
                let Some(prev) = self.flows.get(key) else {
                    continue;
                };
                // Cumulative counters start over on a new socket.
                if flow.received < prev.received || flow.retransmitted < prev.retransmitted {
                    continue;
                }
                if flow.received > prev.received {
                    receiving = true;
                    continue;
                }
                let recent = prev.last_retry.filter(|at| now - at <= RETRY_WINDOW_MS);
                if flow.retransmitted > prev.retransmitted {
                    flow.retrying = recent.is_some();
                    flow.last_retry = Some(now);
                } else {
                    // Retransmissions back off. A flat sample isn't a recovery.
                    flow.retrying = prev.retrying && recent.is_some();
                    flow.last_retry = recent;
                }
            }
        }
        self.flows = flows;
        self.checked = Some(now);
        if self.flows.values().any(|flow| flow.retrying) {
            "retrying"
        } else if receiving {
            "receiving"
        } else {
            "quiet"
        }
    }
}

/// `nettop -L` can reorder the requested columns. Skip process totals: a second
/// connection can be receiving normally while the first is retrying.
fn push_flows(csv: &str) -> Option<HashMap<String, Flow>> {
    let mut lines = csv.lines();
    let header = lines.next()?;
    let column = |name| header.split(',').position(|s| s.trim() == name);
    let state = column("state")?;
    let received = column("bytes_in")?;
    let retries = column("re-tx")?;
    let mut flows = HashMap::new();
    for line in lines {
        let fields: Vec<_> = line.split(',').map(str::trim).collect();
        let Some(key) = fields
            .iter()
            .find(|s| s.starts_with("tcp4 ") || s.starts_with("tcp6 "))
        else {
            continue;
        };
        let (_, remote) = key.split_once("<->")?;
        // APNs normally uses 5223 and can fall back to 443.
        if !(remote.ends_with(":5223") || remote.ends_with(":443"))
            || !fields.get(state)?.eq_ignore_ascii_case("established")
        {
            continue;
        }
        let flow = Flow {
            received: fields.get(received)?.parse().ok()?,
            retransmitted: fields.get(retries)?.parse().ok()?,
            ..Flow::default()
        };
        flows.insert((*key).to_owned(), flow);
    }
    (!flows.is_empty()).then_some(flows)
}

/// Runs on the binary's waiting thread, never on the health or delivery path.
pub(crate) fn monitor(shutdown: &ShutdownSignal, health: &SendHealth) {
    let mut watch = Watch::default();
    health.record_push(now_ms(), "unavailable");
    loop {
        let csv = sample(shutdown);
        let now = now_ms();
        health.record_push(now, watch.observe(csv.as_deref(), now));
        if shutdown.wait(PERIOD) {
            break;
        }
    }
}

fn sample(shutdown: &ShutdownSignal) -> Option<String> {
    let mut cmd = Command::new("/usr/bin/nettop");
    cmd.args([
        "-n",
        "-x",
        "-m",
        "tcp",
        "-p",
        "apsd",
        "-L",
        "1",
        "-J",
        "state,bytes_in,re-tx",
    ]);
    // #3791, 2026-12-27: one process's counters should take far less than
    // 2 s and 64 KiB. Drop an oversized or slow sample instead of blocking.
    capture(&mut cmd, shutdown, Duration::from_secs(2))
}

fn capture(cmd: &mut Command, shutdown: &ShutdownSignal, budget: Duration) -> Option<String> {
    const MAX_BYTES: u64 = 64 * 1024;
    let deadline = Instant::now() + budget;
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline && !shutdown.wait(Duration::from_millis(25)) => {}
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut csv = String::new();
    let n = child
        .stdout
        .take()?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut csv)
        .ok()?;
    (n as u64 <= MAX_BYTES).then_some(csv)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "time,,state,bytes_in,re-tx,\n12:30:00,apsd.10,,100,8,\n";

    fn sample(port: u16, received: u64, retries: u64) -> String {
        format!(
            "{HEADER}12:30:00,tcp4 192.0.2.1:{port}<->192.0.2.2:5223,Established,{received},{retries},\n"
        )
    }

    #[test]
    fn only_repeated_retries_on_the_same_flow_warn_even_during_backoff() {
        let mut watch = Watch::default();
        let mut observe = |second: u64, port, received, retries| {
            let csv = sample(port, received, retries);
            watch.observe(Some(&csv), second * 1_000)
        };
        assert_eq!(observe(0, 1000, 100, 8), "quiet");
        assert_eq!(observe(10, 1000, 100, 8), "quiet");
        assert_eq!(observe(20, 1000, 100, 12), "quiet");
        assert_eq!(observe(30, 1000, 100, 20), "retrying");
        assert_eq!(observe(40, 1000, 100, 20), "retrying");
        assert_eq!(observe(50, 1000, 110, 21), "receiving");
        assert_eq!(observe(60, 1000, 110, 22), "quiet");
        assert_eq!(observe(70, 1001, 110, 23), "quiet");
        assert_eq!(observe(80, 1001, 110, 24), "quiet");
        assert_eq!(observe(90, 1001, 110, 0), "quiet");
        assert_eq!(observe(100, 1001, 110, 1), "quiet");
        assert_eq!(observe(200, 1001, 110, 2), "quiet");
    }

    #[cfg(unix)]
    #[test]
    fn an_absent_or_slow_observer_cannot_block_shutdown() {
        let stop = ShutdownSignal::default();
        let mut missing = Command::new("/nonexistent/ouro-nettop");
        assert!(capture(&mut missing, &stop, PERIOD).is_none());
        let mut slow = Command::new("/bin/sleep");
        slow.arg("10");
        assert!(capture(&mut slow, &stop, Duration::ZERO).is_none());
        stop.trigger();
        assert!(capture(&mut slow, &stop, PERIOD).is_none());
    }

    #[test]
    fn a_busy_second_flow_cannot_mask_retries_and_missing_evidence_is_not_recovery() {
        let mut watch = Watch::default();
        for n in 0..3 {
            let csv = format!(
                "time,,re-tx,state,bytes_in,\n\
                 00:00,tcp6 [2001:db8::1]:1000<->[2001:db8::2]:443,{n},Established,10,\n\
                 00:00,tcp4 192.0.2.1:1001<->192.0.2.3:5223,0,Established,{n},\n"
            );
            let state = watch.observe(Some(&csv), n * 10_000);
            if n == 2 {
                assert_eq!(state, "retrying");
            }
        }
        for input in [
            None,
            Some("unknown format"),
            Some(HEADER),
            Some("time,,state,bytes_in,re-tx,\n00:01,tcp4 l:5223<->r:80,Established,10,3,"),
            Some("time,,state,bytes_in,re-tx,\n00:01,tcp4 l:10<->r:5223,Established,?,3,"),
        ] {
            assert_eq!(watch.observe(input, 30_000), "unavailable");
        }
        assert_eq!(watch.observe(Some(&sample(1001, 0, 10)), 40_000), "quiet");
    }
}
