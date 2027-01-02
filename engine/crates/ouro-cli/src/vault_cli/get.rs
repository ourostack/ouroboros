//! `vault item get`: one saved value of the agent's own vault, for the command behind a pipe.
//!
//! It is the one vault command that gives a value out, so it checks first, in this order: that the
//! output is a pipe, that the item is an ordinary one, and that the login running it is the
//! agent's own or its owner's. Only then is the vault opened. The value goes straight to the pipe,
//! exactly as it was saved.

use super::records::Wiped;
use super::{Agent, Done};
use crate::ax::{OutcomeBuilder, TOOL_NAME};
use crate::{ExecResult, Stdout};
use ouro_core::friend_files::read_friends;
use ouro_core::ouro_cli::shell_word;
use serde_json::Value;
use std::path::Path;
use zeroize::Zeroizing;

type Failed = Box<OutcomeBuilder>;

pub(super) fn run(agent: &Agent, item: &str, field: Option<&str>, stdout: Stdout) -> Done {
    let Some(mut pipe) = stdout.filter(|_| output_is_a_pipe()) else {
        return Err(agent.failed(
            "private_protocol_required",
            "a vault value goes only to a pipe, never to a terminal or file",
            format!("run `{}`", agent.pipeline(item, field)),
        ));
    };
    let list = || {
        format!(
            "find its path with `{TOOL_NAME} vault item list {}`",
            agent.who
        )
    };
    if !is_ordinary(item) {
        return Err(agent.failed(
            "vault_item_denied",
            "this path is reserved or invalid, not an ordinary item",
            list(),
        ));
    }
    if let Some((why, fix)) = refusal(agent) {
        return Err(agent.failed("vault_item_denied", format!("nothing was read: {why}"), fix));
    }
    let contents = agent.contents()?;
    let found = contents.find(item).map_err(|e| agent.cannot_read(&e))?;
    let Some(found) = found else {
        return Err(agent.failed("vault_item_missing", "the vault has no such item", list()));
    };
    let Some(saved) = &found.password else {
        return Err(format_failure(agent));
    };
    let value = pick(agent, saved, field)?;
    pipe.write_all(value.as_bytes())
        .and_then(|()| pipe.flush())
        .map_err(|_| {
            agent.failed(
                "vault_pipe_failed",
                "the value couldn't be written to the pipe",
                "check the receiving command before you try again".into(),
            )
        })?;
    Ok(ExecResult::ProtocolDone)
}

fn format_failure(agent: &Agent) -> Failed {
    agent.failed(
        "vault_item_format",
        "the item has no plain password and no record that `vault item set` wrote",
        "look at it with its own vault client".into(),
    )
}

/// The value `field` names in what the item holds: the whole text of a plain password, or one
/// secret field of a record.
fn pick(
    agent: &Agent,
    saved: &Zeroizing<String>,
    field: Option<&str>,
) -> Result<Zeroizing<String>, Failed> {
    let which = || {
        agent.failed(
            "vault_item_field",
            "the item has several secret fields, or none of that name",
            "name one with `--secret-field <name>`, as it was saved".into(),
        )
    };
    let record = serde_json::from_str(saved).map(Wiped);
    let record = match record {
        Ok(record) if record.is_object() || record.is_array() => record,
        _ if field.is_none_or(|field| field == "password") => return Ok(saved.clone()),
        _ => return Err(which()),
    };
    let fields = record["secretFields"].as_object();
    let Some(fields) = fields.filter(|_| record["schemaVersion"] == 1) else {
        return Err(format_failure(agent));
    };
    let one = match field {
        Some(field) => fields.get(field),
        None if fields.len() == 1 => fields.values().next(),
        None => None,
    };
    let one = one.ok_or_else(which)?.as_str();
    one.filter(|value| !value.trim().is_empty())
        .map(|value| Zeroizing::new(value.to_owned()))
        .ok_or_else(|| format_failure(agent))
}

/// Whether `item` is an item people save, and not one a program manages.
pub(super) fn is_ordinary(item: &str) -> bool {
    let managed = ["runtime", "user-profile", "ops/bitwarden"];
    let under = |folder: &&str| {
        item.strip_prefix(*folder)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    !item.starts_with("providers/")
        && !managed.iter().any(under)
        && !item.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// Why this login may not read the agent's items, and what puts it right. Nothing is written: a
/// read must not make a record, link a login or raise anybody's trust.
fn refusal(agent: &Agent) -> Option<(String, String)> {
    let friends = agent.root.join("friends");
    let folders = [agent.root, friends.as_path()];
    let real = |folder: &&Path| folder.symlink_metadata().is_ok_and(|m| m.is_dir());
    if !folders.iter().all(real) {
        return Some((
            "this machine has no folder of friend records for that agent".into(),
            "check the name, or run this where the agent lives".into(),
        ));
    }
    let see = format!(
        "see them with `ouro friend list --agent {}`",
        shell_word(&agent.name)
    );
    let Ok(records) = read_friends(&friends)
        .into_iter()
        .map(|(_, record)| record)
        .collect::<Result<Vec<Value>, _>>()
    else {
        return Some(("the agent's friend records couldn't be read".into(), see));
    };
    let login = login();
    let names_login = |record: &Value| {
        let ids = record["externalIds"].as_array().into_iter().flatten();
        ids.filter(|id| id["provider"] == "local")
            .filter_map(|id| id["externalId"].as_str())
            .any(|id| login.as_deref().is_some_and(|login| is_login(id, login)))
    };
    let family: Vec<&Value> = records
        .iter()
        .filter(|record| {
            record["kind"] != "agent"
                && record["trustLevel"] == "family"
                && record["admissionState"] != "revoked"
        })
        .collect();
    match family.iter().filter(|record| names_login(record)).count() {
        1 => return None,
        0 => {}
        several => {
            return Some((
                format!(
                    "{several} active family records are linked to this local login, so which of them is the owner isn't clear"
                ),
                format!("{see}, then leave the link on one"),
            ));
        }
    }
    if records.iter().any(names_login) {
        return Some((
            "the records linked to this local login aren't an active family person's".into(),
            format!("{see}, then have the owner correct the trust, or run this as the owner"),
        ));
    }
    // An agent with a login of its own has no record there. Its bundle's folders belong to that
    // login, which no other login can arrange.
    if !family.is_empty() && folders.iter().all(|folder| is_mine(folder)) {
        return None;
    }
    Some((
        "no active family record is linked to this local login, and it isn't the agent's own login, the one its bundle belongs to".into(),
        format!("{see}, then run this as the agent or its linked owner"),
    ))
}

/// Whether the local id `id`, such as `ada` or `ada@laptop`, is the login `login`.
fn is_login(id: &str, login: &str) -> bool {
    if cfg!(windows) {
        // Windows logins are the same in any case, and `whoami` gives them in lower case.
        let name = id.split_once('@').map_or(id, |(name, _)| name);
        return name.eq_ignore_ascii_case(login);
    }
    id.strip_prefix(login)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('@'))
}

/// The system's own name for the login this runs as. The environment could say any.
#[cfg(unix)]
fn login() -> Option<String> {
    id("-un")
}

#[cfg(windows)]
fn login() -> Option<String> {
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let said = answer(&Path::new(&system).join("System32").join("whoami.exe"), &[])?;
    Some(said.rsplit('\\').next().unwrap_or_default().to_owned())
}

#[cfg(unix)]
fn id(what: &str) -> Option<String> {
    let id = ["/usr/bin/id", "/bin/id", "/run/current-system/sw/bin/id"]
        .into_iter()
        .map(Path::new)
        .find(|id| id.exists())?;
    answer(id, &[what])
}

fn answer(program: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let said = String::from_utf8(out.stdout).ok()?;
    let said = said.trim();
    (out.status.success() && !said.is_empty()).then(|| said.to_owned())
}

#[cfg(unix)]
fn is_mine(folder: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let owner = folder.symlink_metadata().map(|m| m.uid().to_string()).ok();
    owner.is_some() && owner == id("-u")
}

#[cfg(windows)]
fn is_mine(_: &Path) -> bool {
    false
}

/// Whether this process's output goes to another one. A terminal and a file would both keep it.
#[cfg(unix)]
fn output_is_a_pipe() -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    let out = std::io::stdout().as_fd().try_clone_to_owned();
    out.and_then(|out| std::fs::File::from(out).metadata())
        .is_ok_and(|m| m.file_type().is_fifo() || m.file_type().is_socket())
}

/// As on Unix. Windows gives a pipe no times, or no description at all, and a file both.
#[cfg(windows)]
fn output_is_a_pipe() -> bool {
    use std::io::IsTerminal;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::AsHandle;
    if std::io::stdout().is_terminal() {
        return false;
    }
    let out = std::io::stdout().as_handle().try_clone_to_owned();
    out.is_ok_and(|out| {
        std::fs::File::from(out)
            .metadata()
            .map_or(true, |m| m.creation_time() == 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_items_people_save_are_ordinary() {
        for item in ["travel/airline", "ops/registrars/x", "runtimes", "a b's|1"] {
            assert!(is_ordinary(item), "{item}");
        }
        for item in [
            "providers/anthropic",
            "runtime",
            "runtime/config",
            "runtime/machines/m/config",
            "user-profile/card",
            "ops/bitwarden/ada",
            "a//b",
            "a/../b",
            "./a",
        ] {
            assert!(!is_ordinary(item), "{item}");
        }
    }

    #[test]
    fn a_local_id_names_one_login() {
        assert!(is_login("ada", "ada"));
        assert!(is_login("ada@laptop", "ada"));
        assert!(!is_login("adam", "ada"));
        assert!(!is_login("ad", "ada"));
    }
}
