//! A sense's own secrets in the login keychain, where `ouro-v2 senses --connect` saves them, so
//! no job or file holds them.

use ouro_core::exec::OutputOnceEnded;
use ouro_core::macos_keychain as mac;
use std::process::Command;
use std::time::Instant;

/// The secret saved for `account` under `service`, or `None` when there is none.
pub fn keychain_secret(service: &str, account: &str) -> Result<Option<String>, String> {
    if cfg!(target_os = "macos") {
        let out = mac::read_secret(
            &["find-generic-password", "-s", service, "-a", account, "-w"],
            Instant::now() + mac::READ_WAIT,
        )
        .map_err(|e| format!("cannot read macOS Keychain: {e}"))?;
        secret_reply(out.code, &out.stdout, 44, "security")
    } else if cfg!(target_os = "linux") {
        let out = Command::new("secret-tool")
            .args(["lookup", "service", service, "account", account])
            .output_once_ended()
            .map_err(|e| format!("cannot run `secret-tool`: {e}"))?;
        secret_reply(out.status.code(), &out.stdout, 1, "secret-tool")
    } else {
        Err("this system has no keychain a sense can read".into())
    }
}

fn secret_reply(
    code: Option<i32>,
    stdout: &[u8],
    missing: i32,
    program: &str,
) -> Result<Option<String>, String> {
    // `security` says 44 for an item it doesn't have, `secret-tool` 1.
    match code {
        Some(0) => {
            let secret = String::from_utf8_lossy(stdout).trim().to_string();
            Ok((!secret.is_empty()).then_some(secret))
        }
        Some(code) if code == missing => Ok(None),
        _ => Err(format!("`{program}` could not read it (exit {code:?})")),
    }
}
