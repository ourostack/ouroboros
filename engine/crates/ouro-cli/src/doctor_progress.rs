//! What doctor had found when its time ran out.
//!
//! `doctor --progress` says on stderr which check it starts, with everything found before it. The
//! doctor that runs another one with a time limit ([`crate::doctor_fleet`]) keeps the last of
//! these, so a check that never answers costs only its own result and those after it.

use crate::doctor_fleet::REPAIRED;
use crate::doctor_report::{self, Line};
use ouro_mind::Diagnostic;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

static SAID: AtomicBool = AtomicBool::new(false);
static REPAIRS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SCANNED: Mutex<Vec<Diagnostic>> = Mutex::new(Vec::new());

/// Has this process say each check from here on.
pub(crate) fn say() {
    SAID.store(true, Ordering::Relaxed);
}

/// `did` was repaired, which each check from here on says too: it is news even if none ends.
pub(crate) fn repaired(did: &[String]) {
    *REPAIRS.lock().unwrap_or_else(PoisonError::into_inner) = did.to_vec();
}

/// The bundle scan found these, which join the report only at its end: each check that starts
/// from here on says them.
pub(crate) fn scanned(findings: &[Diagnostic]) {
    *SCANNED.lock().unwrap_or_else(PoisonError::into_inner) = findings.to_vec();
}

/// `check` starts now, after `found`.
pub(crate) fn checking(check: &str, found: &Value) {
    if SAID.load(Ordering::Relaxed) {
        let did = REPAIRS.lock().unwrap_or_else(PoisonError::into_inner);
        let mut found = found.clone();
        let scanned = SCANNED.lock().unwrap_or_else(PoisonError::into_inner);
        crate::doctor_fix::add_findings(&mut found, &scanned);
        let mut line = line_of(check, &found, &did);
        if found.is_null() {
            line["scanned"] = json!(*scanned);
        }
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

fn line_of(check: &str, found: &Value, repaired: &[String]) -> Value {
    json!({"checking": check, "found": found, "repaired": repaired})
}

/// The progress a line of stderr carries, if it is that.
pub(crate) fn read(line: &str) -> Option<Value> {
    let said: Value = serde_json::from_str(line).ok()?;
    said["checking"].is_string().then_some(said)
}

/// How much this machine has to do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Busy {
    load: f64,
    cores: usize,
    /// Swap in use and all there is, in GB.
    swap: Option<(f64, f64)>,
}

impl Busy {
    pub(crate) fn now() -> Option<Self> {
        let cores = std::thread::available_parallelism().ok()?.get();
        let said = std::fs::read_to_string("/proc/loadavg").ok().or_else(|| {
            let args = ["-n", "vm.loadavg", "vm.swapusage"].map(String::from);
            // 5 s: lane ouroboros-4120 2026-12-28, a swamped Mac is slow to start anything; guess
            let limit = Duration::from_secs(5);
            let ran = crate::doctor_fleet::run_within("sysctl", &args, limit);
            ran.ok().map(|ran| ran.out)
        })?;
        Self::of(&said, cores)
    }

    /// From `/proc/loadavg`, or macOS's `{ 4.65 3.10 2.90 }` with its swap on the next line.
    fn of(said: &str, cores: usize) -> Option<Self> {
        let mut numbers = said.split_whitespace().filter_map(|w| w.parse().ok());
        let after = |name: &str| -> Option<f64> {
            let megabytes = said.split_once(name)?.1.split_whitespace().next()?;
            Some(megabytes.strip_suffix('M')?.parse::<f64>().ok()? / 1024.0)
        };
        Some(Self {
            load: numbers.next()?,
            cores,
            swap: after("used = ")
                .zip(after("total = "))
                .filter(|s| s.1 > 0.0),
        })
    }

    /// Twice as much to run as there are cores, so most of it waits. Lane ouroboros-4120 chose
    /// two on 2026-12-28, a guess: the Mac that ran out of time was at 39.
    #[allow(clippy::cast_precision_loss)]
    fn swamped(&self) -> bool {
        self.load > 2.0 * self.cores as f64
    }

    fn says(&self) -> String {
        let swap = self.swap.map_or_else(String::new, |(used, total)| {
            format!(", with {used:.0} of {total:.0} GB of swap in use")
        });
        format!(
            "This machine had a load of {:.0} on {} cores{swap}",
            self.load, self.cores
        )
    }
}

/// The lines of a doctor stopped after `limit`: what it had found, and one that says which check
/// it was on, for how long, and how `busy` the machine was. `last` is the progress it said last,
/// and how long before it was stopped.
pub(crate) fn ran_out(
    agent: &str,
    limit: Duration,
    last: Option<(Value, Duration)>,
    busy: Option<&Busy>,
) -> Vec<Line> {
    let (said, on) = last.unwrap_or_default();
    let mut lines = match &said["found"] {
        Value::Object(_) => doctor_report::lines(&said["found"]),
        // Nothing but the bundle scan has ended, so no other area is known to be green.
        _ => doctor_report::lines(&json!({"diagnostics": said["scanned"]}))
            .into_iter()
            .filter(|line| !line.ok)
            .collect(),
    };
    // Each area once, under the worst of its lines.
    let mut areas: Vec<(&str, u8)> = Vec::new();
    for line in &lines {
        let bad = match line {
            l if !l.ok => 2,
            l if l.unproven() => 1,
            _ => 0,
        };
        match areas.iter_mut().find(|(area, _)| *area == line.area) {
            Some((_, worst)) => *worst = bad.max(*worst),
            None => areas.push((&line.area, bad)),
        }
    }
    let read: Vec<String> = [(2, "red"), (1, "unproven"), (0, "green")]
        .into_iter()
        .filter_map(|(bad, word)| {
            let of = areas.iter().filter(|a| a.1 == bad);
            let of: Vec<&str> = of.map(|a| a.0).collect();
            (!of.is_empty()).then(|| format!("{word}: {}", of.join(", ")))
        })
        .collect();
    let red = lines.iter().any(|l| !l.ok);
    let check = said["checking"].as_str();

    let mut says = format!(
        "doctor ran out of time for {agent} after {} s, ",
        limit.as_secs()
    );
    says += &match check {
        Some(check) => format!(
            "the last {} s of it checking {check}. No check after that ran",
            on.as_secs()
        ),
        None => "before its first check".into(),
    };
    if !read.is_empty() {
        says += &format!(". Before that, {}", read.join("; "));
    }
    let swamped = busy.is_some_and(Busy::swamped);
    if let Some(busy) = busy {
        says += &format!(". {}", busy.says());
        if swamped {
            says += ", so it was probably too busy";
        }
    }
    if !red && !read.is_empty() {
        says += &format!(". Nothing was found wrong with {agent}");
    }
    let again = "a running agent's daemon runs doctor again by itself";
    let fix = match check {
        _ if swamped => format!(
            "nothing to repair for this line; start no builds or agents here until the load eases, and {again}"
        ),
        Some(check) => format!("find out what kept it so long checking {check}; {again}"),
        None => format!("find out what kept it from starting; {again}"),
    };
    let did = said["repaired"].as_array().into_iter().flatten();
    lines.extend(did.filter_map(|d| Some(Line::green(REPAIRED, d.as_str()?))));
    lines.push(Line {
        area: "doctor".into(),
        ok: false,
        says,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        // The check it was on and the load change while it stays the same problem.
        problem: Some("ran out of time".into()),
        got_to: said["step"].as_u64().unwrap_or(0),
        ..Line::default()
    });
    if let Some(line) = lines.first_mut() {
        line.up = Some(ouro_daemon::senses::peers::Uptime::of(&said["found"]));
    }
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SWAMPED: &str =
        "{ 465.20 300.11 200.00 }\ntotal = 32768.00M  used = 30720.00M  free = 2048.00M\n";

    fn last(lines: &[Line]) -> (&str, &str) {
        let line = lines.last().unwrap();
        assert_eq!((line.area.as_str(), line.ok), ("doctor", false));
        (&line.says, line.fix.as_deref().unwrap())
    }

    #[test]
    fn the_load_is_read_from_either_system() {
        let mac = Busy::of(SWAMPED, 12).unwrap();
        assert_eq!((mac.load, mac.swap), (465.2, Some((30.0, 32.0))));
        let linux = Busy::of("0.52 0.58 0.59 1/389 12345\n", 4).unwrap();
        assert_eq!((linux.load, linux.swap), (0.52, None));
        assert!(mac.swamped() && !linux.swamped());
        assert_eq!(Busy::of("", 4), None);
        assert!(Busy::now().is_some() || cfg!(windows));
    }

    #[test]
    fn a_swamped_machine_is_blamed_only_when_it_is_and_reds_keep_their_own_lines() {
        let found = json!({"lanes": {
            "outward": {"provider": "p", "model": "m", "complete": true},
            "inner": {"provider": "p", "model": "m", "complete": true}}});
        let limit = Duration::from_secs(210);
        let run = |found: &Value, busy: &str| {
            let said = read(&line_of("its peers", found, &["added x".into()]).to_string()).unwrap();
            let last = Some((said, Duration::from_secs(140)));
            ran_out("slugger", limit, last, Busy::of(busy, 12).as_ref())
        };
        let swamped = run(&found, SWAMPED);
        let (says, fix) = last(&swamped);
        assert_eq!(
            says,
            "doctor ran out of time for slugger after 210 s, the last 140 s of it checking its peers. No check after that ran. Before that, green: lanes, work, bundle. This machine had a load of 465 on 12 cores, with 30 of 32 GB of swap in use, so it was probably too busy. Nothing was found wrong with slugger"
        );
        assert!(fix.starts_with("nothing to repair"), "{fix}");

        let mut broken = found;
        broken["lanes"]["inner"]["complete"] = json!(false);
        broken["senses"] = json!([{"sense": "imessage", "ok": true, "says": "connected"}]);
        broken["diagnostics"] = json!([{"severity": "error", "code": "imessage_send_failing",
            "message": "2 failures", "repair": "r", "actor": "agent-runnable"}]);
        let calm = run(&broken, "1.0 1.0 1.0");
        let (says, fix) = last(&calm);
        assert!(
            says.contains("red: imessage, lanes; green: work, bundle"),
            "{says}"
        );
        assert!(!says.contains("too busy") && !says.contains("Nothing was found wrong"));
        assert!(fix.contains("checking its peers;"), "{fix}");
        let lane = calm.iter().find(|l| l.area == "lanes").unwrap();
        assert!(!lane.ok && lane.fix.is_some());
        assert!(calm.contains(&Line::green(REPAIRED, "added x")));

        let mut early = line_of("its running daemon", &Value::Null, &[]);
        early["scanned"] = json!([{"severity": "warning", "code": "state_permissions_loose",
            "message": "others can read `state`", "repair": "r", "actor": "agent-runnable"}]);
        let early = ran_out("slugger", limit, Some((early, limit)), None);
        let areas: Vec<_> = early.iter().map(|l| (l.area.as_str(), l.ok)).collect();
        assert_eq!(areas, [("privacy", false), ("doctor", false)]);
        assert!(last(&early).0.ends_with("Before that, red: privacy"));

        let silent = ran_out("slugger", limit, None, None);
        let (says, _) = last(&silent);
        assert!(says.ends_with("after 210 s, before its first check"));
        assert_eq!(silent.len(), 1);
    }

    #[test]
    fn a_partial_report_keeps_the_daemons_uptime_for_startup_settling() {
        let found = json!({"up_ms": 120_000, "settled_run": 7, "senses": [{
            "sense": "mail", "ok": false, "code": "sense_disconnected",
            "says": "connecting", "fix": "wait", "actor": "agent-runnable"
        }]});
        let said = line_of("its peers", &found, &[]);
        let lines = ran_out(
            "me",
            Duration::from_secs(210),
            Some((said, Duration::ZERO)),
            None,
        );
        assert_eq!(
            lines.iter().find_map(|line| line.up),
            Some(ouro_daemon::senses::peers::Uptime {
                up_ms: Some(120_000),
                settled_run: Some(7),
            })
        );
        assert!(lines.iter().any(|line| line.area == "mail" && line.settles));
    }
}
