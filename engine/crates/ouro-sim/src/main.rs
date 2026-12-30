//! CLI entry point for `ouro-sim`: deterministic seeded fault-injection simulator.
//!
//! Usage:
//!   ouro-sim [--seed <u64>] [--seeds <count>] [--scenario <name>] [--json]

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

use ouro_sim::{ALL_SCENARIOS, DEFAULT_SEEDS, Scenario, run_matrix};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut single_seed: Option<u64> = None;
    let mut seed_count: usize = DEFAULT_SEEDS;
    let mut scenario_filter: Option<Scenario> = None;
    let mut json_mode = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seed" => {
                i += 1;
                let Some(val) = args.get(i).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("--seed requires an integer u64");
                    return ExitCode::from(2);
                };
                single_seed = Some(val);
            }
            "--seeds" => {
                i += 1;
                let Some(val) = args
                    .get(i)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                else {
                    eprintln!("--seeds requires a positive integer");
                    return ExitCode::from(2);
                };
                seed_count = val;
            }
            "--scenario" => {
                i += 1;
                let Some(sc) = args.get(i).and_then(|s| Scenario::parse(s)) else {
                    let names: Vec<&str> = ALL_SCENARIOS.iter().map(|s| s.as_str()).collect();
                    eprintln!("--scenario must be one of: {}", names.join(", "));
                    return ExitCode::from(2);
                };
                scenario_filter = Some(sc);
            }
            "--json" => json_mode = true,
            "--help" | "-h" => {
                println!("ouro-sim [--seed <u64>] [--seeds <count>] [--scenario <name>] [--json]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let seeds: Vec<u64> = match single_seed {
        Some(s) => vec![s],
        None => (1..=seed_count as u64).collect(),
    };
    let scenarios: Vec<Scenario> = match scenario_filter {
        Some(s) => vec![s],
        None => ALL_SCENARIOS.to_vec(),
    };

    let report = run_matrix(&seeds, &scenarios);
    if json_mode {
        if let Ok(text) = serde_json::to_string_pretty(&report) {
            println!("{text}");
        }
    } else {
        println!(
            "ouro-sim: {} seeds x {} scenarios = {} runs | {} checks | {} faults injected | {}",
            report.seeds_run,
            report.scenarios_per_seed,
            report.total_runs,
            report.total_checks,
            report.total_faults_injected,
            if report.passed { "PASS" } else { "FAIL" }
        );
        for fail in &report.failures {
            eprintln!("{fail}");
        }
    }

    if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
