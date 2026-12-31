//! A sense's own secrets in the login keychain, where `ouro-v2 senses --connect` saves them, so
//! no job or file holds them.

use ouro_core::exec::OutputOnceEnded;
use std::process::Command;

/// The secret saved for `account` under `service`, or `None` when there is none.
pub fn keychain_secret(service: &str, account: &str) -> Result<Option<String>, String> {
    let (program, args) = if cfg!(target_os = "macos") {
        let args = vec!["find-generic-password", "-s", service, "-a", account, "-w"];
        ("security", args)
    } else if cfg!(target_os = "linux") {
        let args = vec!["lookup", "service", service, "account", account];
        ("secret-tool", args)
    } else {
        return Err("this system has no keychain a sense can read".into());
    };
    let out = Command::new(program)
        .args(args)
        .output_once_ended()
        .map_err(|e| format!("cannot run `{program}`: {e}"))?;
    // `security` says 44 for an item it doesn't have, `secret-tool` 1.
    let missing = if cfg!(target_os = "macos") { 44 } else { 1 };
    match out.status.code() {
        Some(0) => {
            let secret = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok((!secret.is_empty()).then_some(secret))
        }
        Some(code) if code == missing => Ok(None),
        _ => Err(format!("`{program}` could not read it ({})", out.status)),
    }
}
