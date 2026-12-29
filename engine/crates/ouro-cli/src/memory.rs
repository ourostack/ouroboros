//! Whether this Mac is short of memory, read the one way that answers it.
//!
//! macOS keeps free memory near zero on purpose, so a low free count says nothing. Two signals do:
//! `kern.memorystatus_vm_pressure_level` (1 normal, 2 warning, 4 critical), the system's own
//! verdict, and pages swapped out per second, which says it is paying for the shortage now. That is
//! `vm_stat`'s `swapouts` column. Its `pageout` column counts file-backed pages written back, and can
//! read 0 while the Mac swaps hard.

use crate::doctor_report::Line;
use serde_json::{Value, json};
use std::process::Command;

/// Memory pressure now, or `None` where macOS's signals don't exist. Above normal it takes a
/// second to count the pages swapped out.
pub(crate) fn read() -> Option<Value> {
    let run = |program: &str, args: &[&str]| {
        let out = Command::new(program).args(args).output().ok()?;
        String::from_utf8(out.stdout).ok()
    };
    from(run)
}

fn from(run: impl Fn(&str, &[&str]) -> Option<String>) -> Option<Value> {
    let level = run("sysctl", &["-n", "kern.memorystatus_vm_pressure_level"])?;
    let pressure = match level.trim().parse::<u32>().ok()? {
        0 | 1 => return Some(json!({"pressure": "normal"})),
        2 => "warning",
        _ => "critical",
    };
    let swapouts = run("vm_stat", &["-c", "2", "1"]).and_then(|table| swapouts(&table));
    Some(json!({"pressure": pressure, "swapouts_per_sec": swapouts}))
}

/// The `swapouts` column of the last row, which counts the second before it.
fn swapouts(vm_stat: &str) -> Option<u64> {
    let mut rows = vm_stat
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .skip_while(|cells| !cells.contains(&"swapouts"));
    let column = rows.next()?.iter().position(|name| *name == "swapouts")?;
    rows.last()?.get(column)?.parse().ok()
}

/// The `memory` line. Only critical is red: a warning comes and goes with a build, and a red line
/// is told to an agent (`doctor --tell`).
pub(crate) fn line(memory: &Value) -> Line {
    let pressure = memory["pressure"].as_str().unwrap_or("unknown");
    let out = memory["swapouts_per_sec"].as_u64();
    let swapping = out.map_or_else(String::new, |n| format!(", {n} pages swapped out a second"));
    let ok = pressure != "critical";
    let act = !ok || out.is_some_and(|n| n > 0);
    Line {
        area: "memory".into(),
        ok,
        says: format!("memory pressure is {pressure}{swapping}"),
        fix: act.then(|| {
            "start no builds or agents here until it eases; `top -o mem` shows what holds the memory"
                .into()
        }),
        actor: act.then(|| "agent-runnable".into()),
        problem: (!ok).then(|| "memory pressure is critical".into()),
        ..Line::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n    free   active  pageins  pageout  swapins swapouts   tagged\n   16599   291961  836827K  1917228 1003513K 1028191K   164728\n   13485   295270     4086        0     6912    29292   164573\n";

    fn with(level: &'static str, table: Option<&'static str>) -> Option<Value> {
        from(|program, _| match program {
            "sysctl" => Some(level.to_string()),
            _ => table.map(str::to_string),
        })
    }

    #[test]
    fn pressure_is_the_systems_verdict_and_what_it_swaps_out_now() {
        assert_eq!(with("1\n", None), Some(json!({"pressure": "normal"})));
        assert_eq!(
            with("2\n", Some(TABLE)),
            Some(json!({"pressure": "warning", "swapouts_per_sec": 29292}))
        );
        assert!(line(&with("2\n", Some(TABLE)).unwrap()).fix.is_some());
        assert_eq!(
            with("4\n", Some("nothing")),
            Some(json!({"pressure": "critical", "swapouts_per_sec": null}))
        );
        assert_eq!(with("", None), None);
        assert_eq!(from(|_, _| None), None);
        assert_eq!(read().is_some(), cfg!(target_os = "macos"));
    }

    #[test]
    fn only_critical_is_red_and_a_warning_says_what_to_do_once_pages_go_out() {
        let of = |pressure: &str, out: Option<u64>| {
            line(&json!({"pressure": pressure, "swapouts_per_sec": out}))
        };
        let normal = of("normal", None);
        assert_eq!((normal.ok, normal.fix), (true, None));
        assert_eq!(normal.says, "memory pressure is normal");
        let warning = of("warning", Some(12));
        assert!(warning.ok && warning.fix.is_some());
        assert_eq!(
            warning.says,
            "memory pressure is warning, 12 pages swapped out a second"
        );
        assert_eq!(of("warning", Some(0)).fix, None);
        let critical = of("critical", None);
        assert!(!critical.ok && critical.fix.is_some());
    }
}
