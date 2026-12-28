//! Sends every stored-history shape in `tests/contract/shapes.rs` to each live provider the
//! secrets file has credentials for, and reports which shapes a provider refuses. Then it changes
//! a live model's effort between two steps of one turn, and reports whether that is refused.
//!
//! ```text
//! cargo run -p ouro-providers --example provider_contract -- --secrets-file <path>
//! ```
//!
//! The secrets file is the JSON in the repo secret `OURO_REAL_SMOKE_SECRETS_JSON` (see
//! `tests/contract/live.rs`). Prints a Markdown report; exits 1 when a shape is refused or a
//! provider could not be checked at all, 2 on a usage or file error, 0 otherwise (including
//! when the file names no provider the engine supports, which is reported as a skip).

#[path = "../tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_providers::{TransportConfig, UreqTransport};
use std::process::ExitCode;
use std::sync::Arc;

fn secrets_file() -> Result<String, String> {
    let mut args = std::env::args().skip(1);
    match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--secrets-file"), Some(path), None) => Ok(path),
        _ => Err("usage: provider_contract --secrets-file <path>".into()),
    }
}

fn main() -> ExitCode {
    let secrets = secrets_file().and_then(|path| {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("could not read secrets file {path}: {e}"))?;
        serde_json::from_str(&raw).map_err(|_| format!("secrets file {path} is not valid JSON"))
    });
    let secrets = match secrets {
        Ok(s) => s,
        Err(e) => {
            eprintln!("provider contract: {e}");
            return ExitCode::from(2);
        }
    };
    let (targets, notes) = live::targets(&secrets);
    let transport = Arc::new(UreqTransport::new(&TransportConfig::default()));
    let reports: Vec<live::Report> = targets
        .iter()
        .map(|t| {
            let mut report = live::run(t, transport.clone());
            report
                .outcomes
                .extend(live::effort_change(t, transport.clone()));
            report
        })
        .collect();
    println!("## Provider contract");
    if reports.is_empty() {
        println!(
            "No provider in the secrets file has an engine adapter and a credential; nothing was sent."
        );
    }
    for line in live::render(&reports, &notes) {
        println!("{line}");
    }
    if live::failed(&reports) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
