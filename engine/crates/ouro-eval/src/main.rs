//! CLI entry point for `ouro-eval`: behavioral evaluation runner and resource budget benchmark.
//!
//! Usage:
//!   ouro-eval run [--json]
//!   ouro-eval bench [--iterations <N>] [--settle-ms <MS>] [--senses <N>] [--rss-budget-mb <F64>] [--startup-budget-ms <F64>] [--strict]

use ouro_eval::bench::{BenchConfig, run_budget_bench, run_idle_daemon, run_probe_boot};
use ouro_eval::evals::run_all_evals;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(first) = args.first().map(String::as_str) else {
        print_usage();
        return ExitCode::from(2);
    };

    match first {
        "run" => run_eval_cmd(&args[1..]),
        "bench" => run_bench_cmd(&args[1..]),
        "--probe-boot" => run_probe_boot_cmd(&args[1..]),
        "--idle-daemon" => run_idle_daemon_cmd(&args[1..]),
        "--help" | "-h" => {
            print_usage();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown subcommand `{other}`");
            print_usage();
            ExitCode::from(2)
        }
    }
}

fn print_usage() {
    println!("ouro-eval run [--json]");
    println!(
        "ouro-eval bench [--iterations <N>] [--settle-ms <MS>] [--senses <N>] [--rss-budget-mb <F64>] [--startup-budget-ms <F64>] [--strict]"
    );
}

fn run_eval_cmd(args: &[String]) -> ExitCode {
    let json_mode = args.iter().any(|a| a == "--json");
    let report = run_all_evals();
    if json_mode {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            println!("{s}");
        }
    } else {
        for c in &report.cases {
            println!(
                "[{}] {} ({} assertions): {}",
                if c.passed { "PASS" } else { "FAIL" },
                c.id,
                c.assertions,
                c.detail
            );
        }
    }
    if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_bench_cmd(args: &[String]) -> ExitCode {
    let mut cfg = BenchConfig::default();
    let mut strict = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--iterations" => {
                i += 1;
                let Some(v) = args
                    .get(i)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                else {
                    eprintln!("--iterations requires a positive integer");
                    return ExitCode::from(2);
                };
                cfg.iterations = v;
            }
            "--settle-ms" => {
                i += 1;
                let Some(v) = args.get(i).and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("--settle-ms requires a u64");
                    return ExitCode::from(2);
                };
                cfg.settle_ms = v;
            }
            "--senses" => {
                i += 1;
                let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) else {
                    eprintln!("--senses requires a usize");
                    return ExitCode::from(2);
                };
                cfg.senses = v;
            }
            "--rss-budget-mb" => {
                i += 1;
                let Some(v) = args
                    .get(i)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|n| *n > 0.0)
                else {
                    eprintln!("--rss-budget-mb requires a positive float");
                    return ExitCode::from(2);
                };
                cfg.target_rss_mb = v;
            }
            "--startup-budget-ms" => {
                i += 1;
                let Some(v) = args
                    .get(i)
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|n| *n > 0.0)
                else {
                    eprintln!("--startup-budget-ms requires a positive float");
                    return ExitCode::from(2);
                };
                cfg.target_startup_p95_ms = v;
            }
            "--strict" => strict = true,
            other => {
                eprintln!("unknown argument `{other}`");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Ok(exe) = std::env::current_exe() else {
        eprintln!("could not locate ouro-eval executable");
        return ExitCode::FAILURE;
    };
    match run_budget_bench(&exe, &cfg) {
        Ok(report) => {
            if let Ok(text) = serde_json::to_string_pretty(&report) {
                println!("{text}");
            }
            if strict && !report.all_within_budget {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            eprintln!("bench error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn run_probe_boot_cmd(args: &[String]) -> ExitCode {
    let Some(bundle) = flag_value(args, "--bundle") else {
        eprintln!("--bundle is required");
        return ExitCode::from(2);
    };
    match run_probe_boot(&PathBuf::from(bundle)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run_idle_daemon_cmd(args: &[String]) -> ExitCode {
    let Some(bundle) = flag_value(args, "--bundle") else {
        eprintln!("--bundle is required");
        return ExitCode::from(2);
    };
    let senses = flag_value(args, "--senses")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(3);
    match run_idle_daemon(&PathBuf::from(bundle), senses) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
