//! `ouro-v2 vault ...`: what a person or the agent does with the agent's own credential vault.
//! They take the flags and print the lines `ouro vault ...` does, because scripts read those.
//!
//! No value from the vault is printed, except by `vault item get`, which passes one to a pipe
//! ([`get`]).

mod get;
mod records;
mod write;

use crate::ax::{AxRef, OutcomeBuilder, TOOL_NAME};
use crate::backup_cli::reply;
use crate::{ExecResult, Parsed, Stdout, Usage, failure, flag, ouro_update, shortest_name};
use ouro_core::ouro_cli::shell_word;
use ouro_vault::{
    Address, AgentVault, Contents, StoreKind, UnlockHere, VaultError, VaultErrorKind,
};
use records::{Record, Wiped, runtime_config};
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;

/// Who still reads the vault's runtime settings: ouro-v2 and its senses don't.
const READERS: &str = "ouro's mail, account, rsvp and a2a identity commands";
const SENSE_SETUP: &str = "https://github.com/ourostack/ouroboros/blob/main/docs/migrations/v1-to-v2-cutover.md#phase-3-starting-the-v2-daemon--native-senses";
const AGENT_CONFIG: &str = "runtime/config";

/// The agent a command is about, by the folder its bundle is in, as its unlock is saved.
struct Agent<'a> {
    root: &'a Path,
    name: String,
    /// `--agent <name>`, or what else finds it, for the commands an answer suggests.
    who: String,
}

/// Runs `p`, one of the `vault` commands, for the agent in `root`.
pub(crate) fn run(
    p: &Parsed,
    root: &Path,
    stdin: &mut dyn Read,
    stdout: Stdout,
) -> Result<ExecResult, Usage> {
    let name = root.file_stem().unwrap_or_default().to_string_lossy();
    let agent = Agent {
        root,
        name: name.into_owned(),
        who: shortest_name(root),
    };
    let done = match p.command.as_str() {
        "vault status" => status(p, &agent),
        "vault config status" => config_status(p, &agent),
        "vault config set" => write::config_set(p, &agent, stdin)?,
        "vault item set" => write::item_set(p, &agent, stdin)?,
        "vault item list" => item_list(&agent, prefix(p)?),
        "vault item status" => item_status(&agent, &item_name(p)?),
        _ => {
            if flag(p, "agent").is_none() && flag(p, "bundle").is_none() {
                return Err(usage(
                    p,
                    "--agent",
                    "it needs --agent <name>, so it never reads another agent's vault by mistake",
                ));
            }
            let field = flag(p, "secret-field")
                .map(|field| field_name(p, field))
                .transpose()?;
            get::run(&agent, &item_name(p)?, field.as_deref(), stdout)
        }
    };
    Ok(done.unwrap_or_else(|failed| reply(*failed, String::new())))
}

fn usage(p: &Parsed, thing: &str, problem: &str) -> Usage {
    let example = crate::example_of(&p.command);
    Usage {
        thing: thing.into(),
        problem: problem.into(),
        fix: format!("use `{example}`"),
        valid: vec![example.into()],
    }
}

fn has_break(text: &str) -> bool {
    text.contains(['\r', '\n', '\t'])
}

fn item_name(p: &Parsed) -> Result<String, Usage> {
    let item = flag(p, "item").unwrap_or_default().trim();
    if item.is_empty() || has_break(item) || item.starts_with('/') || item.ends_with('/') {
        return Err(usage(
            p,
            "--item",
            "an item's path is relative, not empty, and has no line break or tab",
        ));
    }
    Ok(item.into())
}

fn field_name(p: &Parsed, field: &str) -> Result<String, Usage> {
    let field = field.trim();
    if field.is_empty() || has_break(field) || field.contains('=') {
        return Err(usage(
            p,
            "--secret-field",
            "a field's name is not empty, and has no line break, tab or `=`",
        ));
    }
    Ok(field.into())
}

fn prefix(p: &Parsed) -> Result<Option<&str>, Usage> {
    let Some(prefix) = flag(p, "prefix").map(str::trim) else {
        return Ok(None);
    };
    if prefix.is_empty() || has_break(prefix) || prefix.starts_with('/') {
        return Err(usage(
            p,
            "--prefix",
            "a prefix is relative, not empty, and has no line break or tab",
        ));
    }
    Ok(Some(prefix))
}

type Done = Result<ExecResult, Box<OutcomeBuilder>>;

impl Agent<'_> {
    fn failed(&self, code: &str, problem: impl Into<String>, fix: String) -> Box<OutcomeBuilder> {
        Box::new(failure("vault", code, problem.into(), fix))
    }

    /// As [`Self::failed`], for what only a person can put right.
    fn needs_person(
        &self,
        code: &str,
        problem: impl Into<String>,
        fix: String,
    ) -> Box<OutcomeBuilder> {
        let mut failed = self.failed(code, problem, fix);
        if let Some(error) = &mut failed.error {
            error.actor = Some("human-required".into());
        }
        failed
    }

    fn config(&self) -> Result<Value, Box<OutcomeBuilder>> {
        ouro_update::object(&self.root.join("agent.json")).ok_or_else(|| {
            self.failed(
                "bundle_unreadable",
                format!(
                    "{} can't be read as JSON",
                    self.root.join("agent.json").display()
                ),
                "name an agent that is here with `--agent <name>`, or mend that file".into(),
            )
        })
    }

    /// The agent's vault, or `None` when its agent.json names none.
    fn vault_if_any(&self) -> Result<Option<AgentVault>, Box<OutcomeBuilder>> {
        let config = self.config()?;
        let email = config["vault"]["email"].as_str().unwrap_or_default();
        if email.trim().is_empty() {
            return Ok(None);
        }
        AgentVault::of(self.root).map(Some).ok_or_else(|| {
            self.failed(
                "vault_elsewhere",
                "a vault's unlock is saved for the agent in ~/AgentBundles, and this bundle is somewhere else",
                format!("run it for the one in ~/AgentBundles, with `--agent {}`", shell_word(&self.name)),
            )
        })
    }

    fn vault(&self) -> Result<AgentVault, Box<OutcomeBuilder>> {
        self.vault_if_any()?.ok_or_else(|| {
            self.needs_person(
                "vault_not_configured",
                format!("{} has no vault in its agent.json", self.name),
                format!("run `ouro vault create --agent {}`", shell_word(&self.name)),
            )
        })
    }

    fn cannot_read(&self, e: &VaultError) -> Box<OutcomeBuilder> {
        let unlock = format!("run `ouro vault unlock --agent {}`", shell_word(&self.name));
        match e.kind {
            VaultErrorKind::Locked | VaultErrorKind::WrongSecret => {
                self.needs_person("vault_locked", e.to_string(), unlock)
            }
            _ => self.failed(
                "vault_read_failed",
                e.to_string(),
                format!("check it with `{TOOL_NAME} vault status {}`", self.who),
            ),
        }
    }

    fn contents(&self) -> Result<Contents, Box<OutcomeBuilder>> {
        self.vault()?.contents().map_err(|e| self.cannot_read(&e))
    }

    /// How a command passes one value of `item` on.
    fn pipeline(&self, item: &str, field: Option<&str>) -> String {
        let field = field.map_or(String::new(), |field| {
            format!(" --secret-field {}", shell_word(field))
        });
        format!(
            "{TOOL_NAME} vault item get {} --item {}{field} | your-command",
            self.who,
            shell_word(item)
        )
    }

    /// The answer `lines`, which are also what the command did.
    fn said(&self, action: &str, summary: String, lines: &[String], data: Value) -> ExecResult {
        let mut out = OutcomeBuilder::done(action, summary);
        out.target = Some(AxRef {
            kind: "vault".into(),
            id: self.name.clone(),
            name: None,
        });
        out.data = Some(data);
        reply(out, lines.join("\n"))
    }

    fn on_v1(&self) -> bool {
        ouro_update::runs_on_v1(self.root)
    }

    fn reader_note(&self) -> Option<String> {
        (!self.on_v1()).then(|| {
            format!(
                "{} runs on ouro-v2. ouro-v2 and its senses don't read this; {READERS} do. A sense takes its settings from the command that starts it: {SENSE_SETUP}",
                self.name
            )
        })
    }
}

/// `local unlock store: <store>`, with what that store is when it isn't the system's keychain.
fn store_line(kind: StoreKind) -> String {
    let how = match kind {
        StoreKind::SealedFile => " (encrypted to this machine and user)",
        StoreKind::PlaintextFile => " (explicit plaintext fallback)",
        _ => "",
    };
    format!("local unlock store: {}{how}", kind.name())
}

fn listed(names: &[String], none: &str) -> String {
    match names {
        [] => none.into(),
        names => names.join(", "),
    }
}

fn status(p: &Parsed, agent: &Agent) -> Done {
    let name = &agent.name;
    let mut lines = vec![format!("agent: {name}")];
    let Some(vault) = agent.vault_if_any()? else {
        let (word, usual) = (shell_word(name), Address::usual(name));
        lines.extend([
            format!("vault: {} at {}", usual.email, usual.server),
            "vault locator: not configured in agent.json".into(),
            "local unlock: not checked".into(),
            String::new(),
            format!("fix: run `ouro vault create --agent {word}` to create this agent's vault, then `ouro auth --agent {word} --provider <provider>`"),
        ]);
        let data = json!({"agent": name, "configured": false});
        let summary = format!("{name} has no vault");
        return Ok(agent.said("vault status", summary, &lines, data));
    };
    let vault = match flag(p, "store") {
        None => vault,
        Some(store) => vault.with_store(StoreKind::named(store)),
    };
    let here = vault.unlock_here();
    let (store, saved) = match &here {
        UnlockHere::Saved(kind) => (Some(*kind), true),
        UnlockHere::Missing(kind) => (Some(*kind), false),
        UnlockHere::Unknown(_) => (None, false),
    };
    lines.extend([
        format!("vault: {} at {}", vault.email(), vault.server()),
        "vault locator: agent.json".into(),
        store.map_or("local unlock store: unavailable".into(), store_line),
        format!(
            "local unlock: {}",
            if saved { "available" } else { "missing" }
        ),
    ]);
    let mut data = json!({
        "agent": name, "configured": true, "email": vault.email(), "server": vault.server(),
        "store": store.map(StoreKind::name), "unlocked": saved,
    });
    match here {
        UnlockHere::Saved(_) => match vault.contents() {
            Ok(contents) => {
                let (said, runtime) = runtime_line(agent, &contents);
                lines.push(said);
                data["runtime"] = runtime;
                let providers = records::providers(&contents);
                lines.push(format!(
                    "provider credentials: {}",
                    if providers.is_empty() {
                        "none stored"
                    } else {
                        ""
                    }
                ));
                lines.extend(providers.iter().map(|(provider, held)| match held {
                    Ok((credentials, config)) => format!(
                        "  {provider}: credential fields {}, config fields {}",
                        listed(credentials, "none"),
                        listed(config, "none")
                    ),
                    Err(why) => format!("  {provider}: {why}"),
                }));
                data["providers"] = providers
                    .into_iter()
                    .map(|(provider, held)| match held {
                        Ok((credentials, config)) => json!({"provider": provider, "credentialFields": credentials, "configFields": config}),
                        Err(why) => json!({"provider": provider, "problem": why}),
                    })
                    .collect();
                unread_line(&contents, &mut lines);
            }
            Err(e) => {
                lines.push(format!("runtime credentials: unavailable ({e})"));
                lines.push(format!("provider credentials: unavailable ({e})"));
                data["problem"] = json!(e.to_string());
            }
        },
        UnlockHere::Missing(_) => {
            let word = shell_word(name);
            lines.extend([
                String::new(),
                format!("The credentials are still in the vault; only this machine's saved copy of the secret that opens it is missing. Run `ouro vault unlock --agent {word}` and enter the secret chosen when this vault was created. It is not this computer's login password."),
                format!("If nobody saved that secret, `ouro vault replace --agent {word}` makes a new empty vault, and `ouro vault recover --agent {word} --from <json>` also imports a JSON credential export."),
            ]);
        }
        UnlockHere::Unknown(e) => {
            lines.extend([String::new(), e.to_string()]);
            data["problem"] = json!(e.to_string());
        }
    }
    let open = if saved {
        "can open"
    } else {
        "has no unlock for"
    };
    let summary = format!("this machine {open} {name}'s vault");
    Ok(agent.said("vault status", summary, &lines, data))
}

fn runtime_line(agent: &Agent, contents: &Contents) -> (String, Value) {
    match runtime_config(contents, AGENT_CONFIG) {
        Record::Kept { fields, revision } => (
            format!(
                "runtime credentials: {} ({revision})",
                listed(&fields, "none stored")
            ),
            json!({"revision": revision, "fields": fields}),
        ),
        Record::Missing if agent.on_v1() => (
            format!(
                "runtime credentials: missing (no runtime credentials stored at vault:{}:{AGENT_CONFIG})",
                agent.name
            ),
            Value::Null,
        ),
        Record::Missing => (
            format!("runtime credentials: none stored (only {READERS} need them)"),
            Value::Null,
        ),
        Record::Invalid(why) => (
            format!("runtime credentials: invalid ({why})"),
            json!({"problem": why}),
        ),
    }
}

/// A list that leaves items out says so, or the reader takes it for all there is.
fn unread_line(contents: &Contents, lines: &mut Vec<String>) {
    let unreadable = contents.unreadable();
    if unreadable > 0 {
        lines.push(format!(
            "{unreadable} more items are in the vault and can't be decrypted"
        ));
    }
}

fn config_status(p: &Parsed, agent: &Agent) -> Done {
    let name = &agent.name;
    let scopes = match flag(p, "scope") {
        Some("all") => &["agent", "machine"][..],
        Some("machine") => &["machine"],
        _ => &["agent"],
    };
    let mut lines = vec![format!("agent: {name}")];
    let mut data = json!({"agent": name});
    let contents = agent.vault()?.contents();
    for scope in scopes {
        let item = match *scope {
            "machine" => format!("runtime/machines/{}/config", machine_id(agent)?),
            _ => AGENT_CONFIG.into(),
        };
        if scopes.len() > 1 {
            lines.push(String::new());
        }
        lines.push(format!("{scope} runtime config item: vault:{name}:{item}"));
        let held = match &contents {
            Ok(contents) => runtime_config(contents, &item),
            Err(e) => {
                let word = shell_word(name);
                lines.extend([
                    "status: unavailable".into(),
                    format!("error: {e}"),
                    format!("fix: run `ouro vault unlock --agent {word}`, or `ouro vault replace --agent {word}` if the secret is lost"),
                ]);
                data[*scope] =
                    json!({"item": item, "status": "unavailable", "problem": e.to_string()});
                continue;
            }
        };
        data[*scope] = match held {
            Record::Kept { fields, revision } => {
                lines.push(format!("status: available ({revision})"));
                lines.push(format!("fields: {}", listed(&fields, "none stored")));
                json!({"item": item, "status": "available", "revision": revision, "fields": fields})
            }
            Record::Missing if agent.on_v1() => {
                lines.extend([
                    "status: missing".into(),
                    format!("error: no runtime credentials stored at vault:{name}:{item}"),
                    format!(
                        "fix: run `ouro-v2 vault config set --agent {} --key <field>{}` to store runtime credentials",
                        shell_word(name),
                        if *scope == "machine" { " --scope machine" } else { "" }
                    ),
                ]);
                json!({"item": item, "status": "missing"})
            }
            Record::Missing => {
                lines.push("status: none stored".into());
                json!({"item": item, "status": "missing"})
            }
            Record::Invalid(why) => {
                lines.extend(["status: invalid".into(), format!("error: {why}")]);
                json!({"item": item, "status": "invalid", "problem": why})
            }
        };
    }
    if let Some(note) = agent.reader_note() {
        lines.extend([String::new(), note]);
    }
    let summary = format!("looked up {name}'s runtime settings; no value is shown");
    Ok(agent.said("vault config status", summary, &lines, data))
}

fn machine_id(agent: &Agent) -> Result<String, Box<OutcomeBuilder>> {
    ouro_core::turn::local_machine_id().map_err(|e| {
        agent.failed(
            "no_machine_id",
            format!("this machine's id can't be read from ~/.ouro-cli/machine.json: {e}"),
            "mend or remove that file, then run this again".into(),
        )
    })
}

fn item_list(agent: &Agent, prefix: Option<&str>) -> Done {
    let contents = agent.contents()?;
    let under = prefix.map(|prefix| format!("{}/", prefix.strip_suffix('/').unwrap_or(prefix)));
    let names = contents.items.iter().map(|item| item.name.clone());
    let mut names: Vec<String> = names
        .filter(|name| under.as_ref().is_none_or(|under| name.starts_with(under)))
        .collect();
    records::sort(&mut names);
    let mut lines = vec![format!("agent: {}", agent.name)];
    lines.extend(prefix.map(|prefix| format!("prefix: {prefix}")));
    lines.push(format!("items: {}", listed(&names, "none stored")));
    unread_line(&contents, &mut lines);
    lines.push("secret values were not printed".into());
    let summary = format!("{} items in {}'s vault", names.len(), agent.name);
    let data = json!({
        "agent": agent.name, "prefix": prefix, "items": names, "unreadable": contents.unreadable(),
    });
    Ok(agent.said("vault item list", summary, &lines, data))
}

fn item_status(agent: &Agent, item: &str) -> Done {
    let contents = agent.contents()?;
    let found = contents.find(item).map_err(|e| agent.cannot_read(&e))?;
    let standing = if found.is_some() {
        "present"
    } else {
        "missing"
    };
    let mut lines = vec![
        format!("agent: {}", agent.name),
        format!("item: vault:{}:{item}", agent.name),
        format!("status: {standing}"),
    ];
    let username = found.and_then(|found| found.username.as_ref());
    lines.extend(username.map(|username| format!("username: {username}")));
    let notes = found.is_some_and(|found| found.has_notes);
    if notes {
        lines.push("notes: present".into());
    }
    lines.push("secret values were not printed".into());
    if found.is_some() && get::is_ordinary(item) {
        lines.extend([
            format!(
                "For a supported item, to pipe one value: {}",
                agent.pipeline(item, None)
            ),
            "Plain passwords cannot be JSON objects or arrays; those are read as structured records."
                .into(),
            "For multiple fields, add --secret-field <name> before the pipe.".into(),
        ]);
    }
    let data = json!({
        "agent": agent.name, "item": item, "present": found.is_some(), "username": username,
        "notes": notes,
    });
    let summary = format!("{item} is {standing} in {}'s vault", agent.name);
    Ok(agent.said("vault item status", summary, &lines, data))
}
