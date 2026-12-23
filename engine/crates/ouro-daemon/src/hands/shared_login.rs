//! `shared_login`: the logins the agent's people share with it in Bitwarden. `ouro vault
//! shared-login` reads them, so v1's client is the only one; this runs it and hands on its words.

use ouro_core::ouro_cli::{output_until, vault_cli};
use ouro_core::{CancelToken, Effect, ToolContext, ToolDescriptor, Trust};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "shared_login",
        "Read the logins your people share with you in Bitwarden. Leave `login` out to list them, without passwords, with the organization they are in and its members. Give `login` to get that one with its password, to sign in yourself; never repeat the password in a message, note or file. When a command needs it, keep it out of this conversation: pipe `~/.ouro-cli/bin/ouro vault shared-login --agent <you> --item <name> | jq -r .password` into the command (a token this tool hides as `[REDACTED]` gets through that way too). Read-only. Family trust.",
        json!({
            "type": "object",
            "properties": {
                "login": {"type": "string", "description": "A login's name, or its site's host or URL (`github.com`)."}
            }
        }),
    )
    .with_effect(Effect::Read, false)
}

pub(super) fn run(
    bundle: &Path,
    input: &Value,
    ctx: &ToolContext,
    cancel: &CancelToken,
) -> Result<String, String> {
    if ctx.trust < Trust::Family {
        return Err(format!(
            "`shared_login` needs Family trust; effective trust is {:?}",
            ctx.trust
        ));
    }
    let (ouro, agent) = vault_cli(bundle).ok_or(
        "this agent has no vault, so it has no Bitwarden account to read shared logins with",
    )?;
    let mut command = Command::new(ouro);
    command.args(["vault", "shared-login", "--agent", &agent]);
    ask(command, input, cancel)
}

fn ask(mut ouro: Command, input: &Value, cancel: &CancelToken) -> Result<String, String> {
    let login = input["login"].as_str().unwrap_or_default().trim();
    if !login.is_empty() {
        ouro.args(["--item", login]);
    }
    let out = output_until(&mut ouro, &|| cancel.is_cancelled())
        .map_err(|e| super::tools::harness_gap(format!("`ouro vault shared-login`: {e}")))?;
    let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    if out.status.success() {
        Ok(said(&out.stdout))
    } else {
        Err(said(&out.stderr))
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script, "ouro"]);
        command
    }

    #[test]
    fn it_hands_on_what_ouro_says_and_why_it_failed() {
        let on = CancelToken::new();
        let echo = || sh(r#"echo "asked:$*""#);
        assert_eq!(ask(echo(), &json!({"login": " "}), &on).unwrap(), "asked:");
        assert_eq!(
            ask(echo(), &json!({"login": "my bank"}), &on).unwrap(),
            "asked:--item my bank"
        );
        let failed = sh("echo part; echo 'No shared login matches' >&2; exit 1");
        assert_eq!(
            ask(failed, &json!({}), &on).unwrap_err(),
            "No shared login matches"
        );
    }

    #[test]
    fn a_cancelled_turn_stops_it() {
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            stop.cancel();
        });
        let began = std::time::Instant::now();
        assert!(ask(sh("sleep 60"), &json!({}), &cancel).is_err());
        assert!(began.elapsed().as_secs() < 50);
    }

    #[test]
    fn only_family_may_ask_and_an_agent_without_a_vault_is_told_so() {
        let dir = tempfile::tempdir().unwrap();
        let try_as = |trust| {
            let ctx = ToolContext {
                bundle_id: String::new(),
                session_id: "cli".into(),
                trust,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            };
            run(dir.path(), &json!({}), &ctx, &CancelToken::new()).unwrap_err()
        };
        assert!(try_as(Trust::Friend).contains("needs Family trust"));
        assert!(try_as(Trust::Family).contains("has no vault"));
    }
}
