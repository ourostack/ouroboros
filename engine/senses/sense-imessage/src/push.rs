//! What this Mac can see of Apple's push transport, independently of BlueBubbles.
//! An idle socket and a silently dropped one look alike until traffic resumes.

use crate::{SendHealth, ShutdownSignal};
use ouro_sense_sdk::now_ms;
use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// 10 s: tooling drain 2026-12-27, match the usual catch-up cadence; derived.
const PERIOD: Duration = Duration::from_secs(10);
// 5 s: Slugger 2026-12-27, allow headroom over the 2.48 s sample on a busy Mac (#3791); derived.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(5);
// 60 s: tooling drain 2026-12-27, require two increases within #3791's minute to filter a burst; guess.
const RETRY_WINDOW_MS: u64 = 60_000;

// Samples start a period apart. The next good one after a miss can also
// take its full budget before we see its counters.
pub(crate) fn fresh(at: u64, now: u64) -> bool {
    now.checked_sub(at)
        .is_some_and(|age| Duration::from_millis(age) <= PERIOD * 2 + SAMPLE_TIMEOUT)
}

#[derive(Default)]
struct Flow {
    received: u64,
    retransmitted: u64,
    connecting: bool,
    last_retry: Option<u64>,
    retrying: bool,
}

#[derive(Default)]
struct Watch {
    flows: HashMap<String, Flow>,
    checked: Option<u64>,
    missed: bool,
    // Traffic on connections that were already working alongside a stalled one
    // cannot establish its recovery, even when the stalled connection disappears.
    unrelated: HashSet<String>,
}

impl Watch {
    fn observe(&mut self, csv: Option<&str>, now: u64) -> &'static str {
        let current = self.checked.is_some_and(|at| fresh(at, now));
        let Some(mut flows) = csv.and_then(push_flows) else {
            if current && !self.missed {
                self.missed = true;
                // Keep a live warning and the baseline, but a missed read
                // can't prove the Mac is still receiving.
                if self.flows.values().any(|flow| flow.retrying) {
                    return "retrying";
                }
            } else {
                self.flows.clear();
                self.checked = None;
            }
            return "unavailable";
        };
        self.missed = false;
        let mut receiving = false;
        if current {
            for (key, flow) in &mut flows {
                let Some(prev) = self.flows.get(key) else {
                    continue;
                };
                // Cumulative counters start over on a new socket.
                if flow.received < prev.received || flow.retransmitted < prev.retransmitted {
                    continue;
                }
                if flow.received > prev.received {
                    receiving |= !self.unrelated.contains(key);
                    continue;
                }
                if flow.connecting != prev.connecting {
                    continue;
                }
                let recent = prev.last_retry.filter(|at| now - at <= RETRY_WINDOW_MS);
                if flow.retransmitted > prev.retransmitted || flow.connecting {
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
            self.unrelated = self
                .flows
                .iter()
                .filter(|(_, f)| !f.retrying)
                .map(|(key, _)| key.clone())
                .collect();
            "retrying"
        } else if receiving {
            self.unrelated.clear();
            "receiving"
        } else if self.flows.values().all(|f| f.connecting) {
            "connecting"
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
        if !(remote.ends_with(":5223") || remote.ends_with(":443")) {
            continue;
        }
        let connecting = match fields.get(state)?.to_ascii_lowercase().as_str() {
            "established" => false,
            "synsent" | "syn_sent" | "syn-sent" => true,
            _ => continue,
        };
        let flow = Flow {
            received: fields.get(received)?.parse().ok()?,
            retransmitted: fields.get(retries)?.parse().ok()?,
            connecting,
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
        let started = Instant::now();
        let csv = sample(shutdown);
        let now = now_ms();
        let state = watch.observe(csv.as_deref(), now);
        health.record_push(watch.checked.unwrap_or(now), state);
        if shutdown.wait(PERIOD.saturating_sub(started.elapsed())) {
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
    capture(&mut cmd, shutdown, SAMPLE_TIMEOUT)
}

fn capture(cmd: &mut Command, shutdown: &ShutdownSignal, budget: Duration) -> Option<String> {
    // 64 KiB: tooling drain 2026-12-27, bound memory for a single process's counters; guess.
    const MAX_BYTES: usize = 64 * 1024;
    let deadline = Instant::now() + budget;
    // Keep both reading and waiting under the same deadline, even if the
    // command exits with its output still open.
    let (mut reader, writer) = UnixStream::pair().ok()?;
    reader.set_nonblocking(true).ok()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .ok()?;
    cmd.stdout(Stdio::null());
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    while Instant::now() < deadline {
        match reader.read(&mut chunk) {
            Ok(0) => match child.try_wait() {
                Ok(Some(status)) if status.success() => return String::from_utf8(bytes).ok(),
                Ok(None) => {}
                _ => break,
            },
            Ok(n) if bytes.len() + n <= MAX_BYTES => {
                bytes.extend_from_slice(&chunk[..n]);
                continue;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            _ => break,
        }
        if shutdown.wait(Duration::from_millis(25)) {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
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
    fn a_missed_sample_between_retries_on_a_busy_mac_preserves_the_warning() {
        // macOS 27.3.1 has no time column. Each apsd has its own counters.
        let counters = |retries: u64, other: u64| {
            format!(
                ",state,bytes_in,re-tx,\n\
                 apsd.10,,100,{retries},\n\
                 tcp4 192.0.2.1:1000<->192.0.2.2:5223,Established,100,{retries},\n\
                 apsd.20,,{other},0,\n\
                 tcp4 192.0.2.1:1001<->192.0.2.3:5223,Established,{other},0,\n"
            )
        };
        let mut watch = Watch::default();
        assert_eq!(watch.observe(Some(&counters(0, 1)), 0), "quiet");
        assert_eq!(watch.observe(Some(&counters(8, 2)), 10_000), "receiving");
        watch.observe(None, 25_000);
        // A timeout followed by a 2.48 s read, as long as the reporter's slowest sample.
        assert_eq!(watch.observe(Some(&counters(16, 3)), 32_480), "retrying");
        assert_eq!(watch.observe(None, 45_000), "retrying");
        assert_eq!(watch.observe(None, 50_000), "unavailable");
        assert_eq!(watch.observe(Some(&counters(24, 4)), 51_000), "quiet");
        // The other process is still receiving. That doesn't prove recovery here.
        assert_eq!(watch.observe(Some(&counters(32, 5)), 61_000), "quiet");
        watch.observe(None, 71_000);
        assert_eq!(watch.observe(Some(&counters(40, 6)), 120_000), "quiet");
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

    #[test]
    fn health_reports_only_the_current_result_and_expires_stale_evidence() {
        let health = SendHealth::new();
        let mut watch = Watch::default();
        let now = now_ms();
        for n in 0..3 {
            let at = now - 20_000 + n * 10_000;
            health.record_push(at, watch.observe(Some(&sample(1000, 1, n)), at));
        }
        let body = serde_json::to_value(health.snapshot()).unwrap();
        assert_eq!(body["apple_push"], "retrying");
        assert!(!body.to_string().contains("192.0.2."));
        health.record_push(now - 30_000, "retrying");
        assert_eq!(health.snapshot().apple_push.as_deref(), Some("unavailable"));
    }

    #[test]
    fn an_absent_or_slow_observer_cannot_block_shutdown() {
        let stop = ShutdownSignal::default();
        let mut output = Command::new("/bin/echo");
        output.arg("sample");
        assert_eq!(
            capture(&mut output, &stop, PERIOD).as_deref(),
            Some("sample\n")
        );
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
        assert_eq!(watch.observe(None, 30_000), "retrying");
        for input in [
            Some("unknown format"),
            Some(HEADER),
            Some("time,,state,bytes_in,re-tx,\n00:01,tcp4 l:5223<->r:80,Established,10,3,"),
            Some("time,,state,bytes_in,re-tx,\n00:01,tcp4 l:10<->r:5223,Established,?,3,"),
        ] {
            assert_eq!(watch.observe(input, 40_000), "unavailable");
        }
        assert_eq!(watch.observe(Some(&sample(1001, 0, 10)), 40_000), "quiet");
    }

    #[test]
    fn a_second_connection_does_not_clear_a_stalled_one_even_after_it_disappears() {
        let mut watch = Watch::default();
        for n in 0..11 {
            let mut csv = sample(1001, n, 0);
            if n < 10 {
                csv.push_str(&sample(1000, 50, n.min(2))[HEADER.len()..]);
            }
            let state = watch.observe(Some(&csv), n * 10_000);
            match n {
                2..=8 => assert_eq!(state, "retrying"),
                9 | 10 => assert_eq!(state, "quiet"),
                _ => {}
            }
        }
        assert_eq!(watch.observe(Some(&sample(1002, 10, 0)), 110_000), "quiet");
        assert_eq!(
            watch.observe(Some(&sample(1002, 20, 0)), 120_000),
            "receiving"
        );
    }

    #[test]
    fn a_connection_that_cannot_open_is_different_from_an_unreadable_sample() {
        let mut watch = Watch::default();
        let csv = sample(1000, 0, 0).replace("Established", "SynSent");
        assert_eq!(watch.observe(Some(&csv), 0), "connecting");
        assert_eq!(watch.observe(Some(&csv), 10_000), "connecting");
        assert_eq!(watch.observe(Some(&csv), 20_000), "retrying");
        assert_eq!(watch.observe(None, 30_000), "retrying");
        assert_eq!(watch.observe(None, 40_000), "unavailable");
    }
}
