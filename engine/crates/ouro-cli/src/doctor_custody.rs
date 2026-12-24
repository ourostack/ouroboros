//! `ouro-v2 doctor --probe`'s custody findings: for each provider a lane uses, whether its
//! credential has a copy in the agent's vault, and whether v2 can read that copy.
//!
//! A finding claims only what was checked:
//! - **readable**: v2 read a copy from the agent's vault.
//! - **backup only** (`custody_provider_backup_only`): v2 reads no vault yet, and the agent's
//!   vault holds the provider's item. That proves the backup, not a copy on this machine.
//! - **absent** (`custody_provider_not_backed_up`): the vault was asked and holds no copy.
//! - **not configured** (`custody_provider_vault_not_configured`): agent.json names no vault.
//!   That says nothing about copies elsewhere.
//! - **unknown** (`custody_provider_backup_unknown`): the vault couldn't be asked, or its answer
//!   couldn't be read; the finding says which, never what was printed.
//!
//! For a provider v2 cannot read, the vault is asked with the installed
//! `~/.ouro-cli/bin/ouro vault item status`, which says whether an item is there and never prints
//! a value. It is asked only for the bundle `ouro` knows by its folder, `~/AgentBundles/<name>.ouro`,
//! and only that bundle's findings name `ouro` commands. None of this can bring a lost credential
//! back: it reads no value.

use ouro_daemon::Daemon;
use ouro_daemon::credentials::{CredentialError, CredentialManager, no_node, output_by};
use ouro_mind::{Bundle, Diagnostic, LaneName, RepairActor, Severity};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const BACKUP_ONLY: &str = "custody_provider_backup_only";
const ABSENT: &str = "custody_provider_not_backed_up";
const NOT_CONFIGURED: &str = "custody_provider_vault_not_configured";
const UNKNOWN: &str = "custody_provider_backup_unknown";

/// For every vault ask in one probe together.
// 30 s: drain worker 12-22, a vault sign-in and sync answers in seconds, and a remote `--probe` has 90 s for this and its live model calls; guess, not measured
const VAULT_ASK_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn probe(daemon: &Daemon) -> (Vec<Diagnostic>, Vec<String>) {
    let bundle = daemon.bundle();
    let home = ouro_mind::user_home_dir();
    let deadline = Instant::now() + VAULT_ASK_LIMIT;
    let known = known_as(bundle.root(), home.as_deref());
    let ouro = match home.as_deref() {
        Some(home) => trusted_ouro(home, bundle.root()),
        None => Err("there is no home folder to find `~/.ouro-cli/bin/ouro` in".into()),
    };
    check_with_readable(bundle, daemon.credentials(), known, |agent, provider| {
        let ouro = ouro.as_ref().map_err(|why| Unasked {
            why: why.clone(),
            fix: "check `~/.ouro-cli/bin/ouro`: doctor runs only that `ouro`, and only when it resolves to a file outside every agent bundle. Then run `ouro-v2 doctor --probe` again".into(),
        })?;
        item_status(ouro, agent, provider, deadline).map_err(|why| Unasked {
            why,
            fix: see_why(agent, provider),
        })
    })
}

/// Why the vault couldn't say, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unasked {
    why: String,
    fix: String,
}

fn see_why(agent: &str, provider: &str) -> String {
    format!(
        "run `ouro vault item status --agent {agent} --item providers/{provider}` to see why, then `ouro-v2 doctor --probe` again"
    )
}

/// A name doctor will put in a command: letters, digits, `.`, `_` and `-`, starting with a
/// letter or digit, so it can't read as a flag or a path.
fn plain(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The name `ouro` knows `bundle`'s agent by: its folder's, but only when the bundle is
/// `~/AgentBundles/<name>.ouro` itself, not another bundle with the same folder name.
fn known_as(bundle: &Path, home: Option<&Path>) -> Result<String, String> {
    let name = bundle
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".ouro"))
        .filter(|n| plain(n))
        .ok_or("the bundle's folder isn't `<name>.ouro` with a plain name")?;
    let theirs = home
        .map(|h| h.join("AgentBundles").join(format!("{name}.ouro")))
        .ok_or("there is no home folder to find `~/AgentBundles` in")?;
    match (theirs.canonicalize(), bundle.canonicalize()) {
        (Ok(a), Ok(b)) if a == b => Ok(name.to_string()),
        _ => Err(format!(
            "`ouro` knows an agent only by its folder in `~/AgentBundles`, and this bundle isn't `~/AgentBundles/{name}.ouro`"
        )),
    }
}

/// `~/.ouro-cli/bin/ouro`, resolved. Refused when it is missing, can't be resolved, isn't a
/// file, or resolves into an agent bundle, which anyone who can write to the bundle controls.
fn trusted_ouro(home: &Path, bundle: &Path) -> Result<PathBuf, String> {
    let installed = home.join(".ouro-cli/bin/ouro");
    if installed.symlink_metadata().is_err() {
        return Err("`ouro` isn't installed at `~/.ouro-cli/bin/ouro`".into());
    }
    let real = installed
        .canonicalize()
        .map_err(|_| "`~/.ouro-cli/bin/ouro` can't be resolved")?;
    if !real.is_file() {
        return Err("`~/.ouro-cli/bin/ouro` isn't a file".into());
    }
    let roots = [bundle.to_path_buf(), home.join("AgentBundles")];
    let in_bundle = roots
        .iter()
        .filter_map(|r| r.canonicalize().ok())
        .any(|r| real.starts_with(r))
        || real.ancestors().any(|a| {
            a.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".ouro"))
        });
    if in_bundle {
        return Err(
            "`~/.ouro-cli/bin/ouro` resolves into an agent bundle, so doctor won't run it".into(),
        );
    }
    Ok(real)
}

#[cfg(test)]
fn check(
    bundle: &Bundle,
    creds: &CredentialManager,
    known: Result<String, String>,
    ask: impl FnMut(&str, &str) -> Result<bool, Unasked>,
) -> Vec<Diagnostic> {
    check_with_readable(bundle, creds, known, ask).0
}

/// Findings and confirmed reads for the bundle's lane providers. Only `known` bundles may
/// use `ask` to check a backup v2 cannot read.
fn check_with_readable(
    bundle: &Bundle,
    creds: &CredentialManager,
    known: Result<String, String>,
    mut ask: impl FnMut(&str, &str) -> Result<bool, Unasked>,
) -> (Vec<Diagnostic>, Vec<String>) {
    let mut readable = Vec::new();
    let agent = &bundle.agent;
    let providers: BTreeSet<String> = [LaneName::Outward, LaneName::Inner]
        .into_iter()
        .flat_map(|lane| {
            agent.lane(lane).provider.clone().into_iter().chain(
                ouro_daemon::parse_lane_fallbacks(agent, lane)
                    .into_iter()
                    .map(|target| target.provider),
            )
        })
        .filter(|provider| provider != ouro_daemon::SYNTHETIC_PROVIDER)
        .collect();
    let configured = agent.vault.email.is_some();
    let findings = providers
        .into_iter()
        .filter_map(|p| {
            let (code, message, actor, repair) = if !plain(&p) {
                (
                    UNKNOWN,
                    format!(
                        "whether the agent's vault holds the `{p}` credential is unknown: the provider's name isn't one doctor will put in a command"
                    ),
                    RepairActor::AgentRunnable,
                    "check the lanes' provider names in agent.json".to_string(),
                )
            } else if creds.vault_reads_provider(&p) {
                match creds.provider_has_vault_copy(&p) {
                    Ok(true) => {
                        readable.push(p);
                        return None;
                    }
                    Ok(false) => (
                        ABSENT,
                        format!("the `{p}` credential has no copy in the vault v2 reads"),
                        RepairActor::HumanRequired,
                        if creds.vault_connected() {
                            format!(
                                "the owner gives the credential to `ouro-v2 auth --bundle <bundle> --provider {p} --credential-stdin`, which stores it in that vault"
                            )
                        } else if let Ok(name) = &known {
                            format!("save `{p}` to this agent's vault on a supported host: `ouro auth --agent {name} --provider {p}`")
                        } else {
                            format!("save `{p}` to this agent's vault on a supported host")
                        },
                    ),
                    Err(e) => (
                        UNKNOWN,
                        match e {
                            // The reader's own words: of what `ouro` printed, only its code and the vault's answer.
                            CredentialError::Backend { detail, .. } if !creds.vault_connected() => format!(
                                "whether the agent's vault holds the `{p}` credential is unknown: {detail}"
                            ),
                            _ => format!(
                                "v2 couldn't read the agent's vault, so whether it holds the `{p}` credential is unknown"
                            ),
                        },
                        RepairActor::AgentRunnable,
                        match &known {
                            Ok(name) if !creds.vault_connected() && cfg!(windows) => format!(
                                "verify the Windows vault reader is installed, then run `ouro vault unlock --agent {name}` under the Windows account running the copy and retry `ouro-v2 doctor --probe`"
                            ),
                            Ok(name) if !creds.vault_connected() => format!(
                                "run `ouro vault provider-credential --agent {name} | wc -c` under the account running the copy to see why it can't read the vault, fix what it says (often `ouro vault unlock --agent {name}`), then retry `ouro-v2 doctor --probe`"
                            ),
                            Ok(name) => see_why(name, &p),
                            Err(_) => "make the vault v2 reads answer again, then run `ouro-v2 doctor --probe` again".into(),
                        },
                    ),
                }
            } else if !configured {
                (
                    NOT_CONFIGURED,
                    format!(
                        "the `{p}` credential can't be backed up to a vault: agent.json names no vault for this agent"
                    ),
                    RepairActor::HumanChoice,
                    match &known {
                        Ok(name) => format!(
                            "the owner decides whether this agent gets a vault; `ouro vault create --agent {name}` makes one"
                        ),
                        Err(_) => "the owner decides whether this agent gets a vault".into(),
                    },
                )
            } else {
                match known.as_ref().map(|name| (name, ask(name, &p))) {
                    Ok((name, Ok(true))) => (
                        BACKUP_ONLY,
                        format!(
                            "the agent's vault holds a copy of the `{p}` credential (`providers/{p}`), but v2 can't read the vault yet: if this machine has no copy v2 can read, or loses it, the lane stops until someone puts one back"
                        ),
                        RepairActor::AgentRunnable,
                        format!(
                            "confirm the vault's copy still works with `ouro auth verify --agent {name} --provider {p}`; this clears once ouro-v2 reads the vault itself (ourostack/ouroboros#3017)"
                        ),
                    ),
                    Ok((name, Ok(false))) => (
                        ABSENT,
                        format!(
                            "the `{p}` credential has no copy in the agent's vault: `ouro vault item status` says `providers/{p}` is missing"
                        ),
                        RepairActor::HumanRequired,
                        format!(
                            "the owner signs in with `ouro auth --agent {name} --provider {p}`, which stores the credential in the vault"
                        ),
                    ),
                    Ok((_, Err(unasked))) => (
                        UNKNOWN,
                        format!(
                            "v2 can't read the agent's vault yet, and whether it holds the `{p}` credential is unknown: {}",
                            unasked.why
                        ),
                        RepairActor::AgentRunnable,
                        unasked.fix,
                    ),
                    Err(why) => (
                        UNKNOWN,
                        format!(
                            "v2 can't read the agent's vault yet, and whether it holds the `{p}` credential is unknown: {why}"
                        ),
                        RepairActor::HumanChoice,
                        "doctor asks the vault only for an agent's bundle in `~/AgentBundles`; the owner checks this bundle's vault another way".into(),
                    ),
                }
            };
            Some(Diagnostic::new(Severity::Error, code, message, actor, repair))
        })
        .collect();
    (findings, readable)
}

/// Runs `ouro vault item status` for `providers/<provider>` with no shell, no stdin and its
/// stderr dropped, stopping it and all it started at `deadline`. Says why when there is no
/// answer, in its own words: nothing `ouro` printed is repeated.
fn item_status(
    ouro: &Path,
    agent: &str,
    provider: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let item = format!("providers/{provider}");
    let mut command = Command::new(ouro);
    command.args(["vault", "item", "status", "--agent", agent, "--item", &item]);
    let asked = "`ouro vault item status`";
    let out = match output_by(&mut command, Some(deadline)) {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err("`ouro` isn't installed here".into());
        }
        Err(e) if e.kind() == ErrorKind::TimedOut => {
            return Err(format!(
                "{asked} gave no answer within the probe's {} s",
                VAULT_ASK_LIMIT.as_secs()
            ));
        }
        Err(_) => return Err(format!("{asked} couldn't start")),
    };
    if !out.status.success() {
        if let Some(why) = no_node(&out.stderr) {
            return Err(why.into());
        }
        return Err(match out.status.code() {
            Some(code) => format!("{asked} refused or failed (exit code {code})"),
            None => format!("{asked} was stopped"),
        });
    }
    present(&String::from_utf8_lossy(&out.stdout), agent, &item)
        .ok_or_else(|| format!("{asked} gave an answer doctor can't read"))
}

/// Whether `ouro vault item status`'s answer says `item` is present: `None` unless it has
/// exactly one `agent:`, `item:` and `status:` field, they name this agent and item, and the
/// status is `present` or `missing`.
fn present(stdout: &str, agent: &str, item: &str) -> Option<bool> {
    let lines: Vec<&str> = stdout.lines().map(str::trim_end).collect();
    let field = |key: &str| {
        let mut found = lines.iter().filter_map(|l| l.strip_prefix(key));
        let one = found.next()?.trim_start();
        found.next().is_none().then_some(one)
    };
    if field("agent:")? != agent || field("item:")? != format!("vault:{agent}:{item}") {
        return None;
    }
    match field("status:")? {
        "present" => Some(true),
        "missing" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_core::redact::SecretRedactor;
    use ouro_daemon::credentials::{MemoryKeychain, MemoryVaultBackend, VaultSecretBackend};
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn bundle(dir: &Path, name: &str, vault: Option<Value>) -> Bundle {
        let root = dir.join(format!("{name}.ouro"));
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let mut agent = json!({
            "name": name,
            "outward": {"provider": "github-copilot", "model": "claude-opus-5.5"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        });
        if let Some(vault) = vault {
            agent["vault"] = vault;
        }
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        Bundle::load(&root).unwrap()
    }

    fn vaulted(dir: &Path) -> Bundle {
        bundle(
            dir,
            "keeper",
            Some(json!({"email": "keeper@vault.invalid", "serverUrl": "https://vault.invalid"})),
        )
    }

    /// The keychain is empty: the original symptom, a credential this machine lost.
    fn creds() -> CredentialManager {
        CredentialManager::new("keeper", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(MemoryKeychain::new()))
    }

    fn keeper() -> Result<String, String> {
        Ok("keeper".into())
    }

    struct RefusingVault;

    impl VaultSecretBackend for RefusingVault {
        fn get_secret(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Err("synthetic refusal sk-synthetic-not-a-secret".into())
        }
        fn set_secret(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Err("synthetic refusal".into())
        }
        fn delete_secret(&self, _: &str, _: &str) -> Result<(), String> {
            Err("synthetic refusal".into())
        }
        fn backend_name(&self) -> &'static str {
            "refusing-vault"
        }
    }

    fn one(found: Vec<Diagnostic>) -> Diagnostic {
        assert_eq!(found.len(), 1, "{found:?}");
        let d = found.into_iter().next().unwrap();
        assert!(d.message.contains("`github-copilot`"), "{}", d.message);
        d
    }

    fn not_asked(_: &str, _: &str) -> Result<bool, Unasked> {
        panic!("the vault must not be asked through `ouro` here")
    }

    #[test]
    fn without_a_vault_reader_the_agents_vault_says_backup_only_absent_or_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let asked = std::cell::RefCell::new(Vec::new());
        let answer = |a: Result<bool, Unasked>| {
            let asked = &asked;
            move |agent: &str, provider: &str| {
                asked.borrow_mut().push(format!("{agent} {provider}"));
                a.clone()
            }
        };

        let backup = one(check(&bundle, &creds(), keeper(), answer(Ok(true))));
        assert_eq!(backup.code, BACKUP_ONLY);
        assert_eq!(backup.actor, RepairActor::AgentRunnable);
        assert!(
            backup
                .message
                .contains("if this machine has no copy v2 can read")
        );
        assert!(
            !backup.message.contains("only this machine's copy"),
            "a backup proves the backup, not a copy here"
        );
        assert!(
            backup
                .repair
                .contains("ouro auth verify --agent keeper --provider github-copilot")
        );

        let absent = one(check(&bundle, &creds(), keeper(), answer(Ok(false))));
        assert_eq!(absent.code, ABSENT);
        assert!(
            absent
                .message
                .contains("`providers/github-copilot` is missing")
        );
        assert_eq!(
            absent.actor,
            RepairActor::HumanRequired,
            "a sign-in is the owner's"
        );

        let unknown = one(check(
            &bundle,
            &creds(),
            keeper(),
            answer(Err(Unasked {
                why: "`ouro vault item status` refused or failed (exit code 1)".into(),
                fix: "see why".into(),
            })),
        ));
        assert_eq!(unknown.code, UNKNOWN);
        assert_eq!(unknown.actor, RepairActor::AgentRunnable);
        assert!(
            unknown
                .message
                .ends_with("is unknown: `ouro vault item status` refused or failed (exit code 1)")
        );
        assert_eq!(unknown.repair, "see why");
        assert_eq!(*asked.borrow(), ["keeper github-copilot"; 3]);
    }

    #[test]
    fn a_bundle_ouro_doesnt_know_gets_no_ouro_command_and_is_not_asked() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        vaulted(&home.join("AgentBundles"));
        let namesake = vaulted(&dir.path().join("elsewhere"));
        let known = known_as(namesake.root(), Some(&home));
        assert!(
            known
                .as_ref()
                .unwrap_err()
                .contains("isn't `~/AgentBundles/keeper.ouro`")
        );
        let found = one(check(&namesake, &creds(), known, not_asked));
        assert_eq!(found.code, UNKNOWN);
        assert_eq!(found.actor, RepairActor::HumanChoice);
        assert!(!found.repair.contains("--agent"), "{}", found.repair);

        let loner = bundle(&dir.path().join("elsewhere"), "loner", None);
        let found = one(check(&loner, &creds(), Err("elsewhere".into()), not_asked));
        assert_eq!(found.code, NOT_CONFIGURED);
        assert!(!found.repair.contains("--agent"), "{}", found.repair);
    }

    #[test]
    fn only_plain_names_reach_a_command() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        for name in ["-rf", "a b", ".hidden"] {
            let root = home.join("AgentBundles").join(format!("{name}.ouro"));
            std::fs::create_dir_all(&root).unwrap();
            assert!(known_as(&root, Some(&home)).is_err(), "{name}");
        }
        let root = home.join("AgentBundles/keeper.ouro");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(known_as(&root, Some(&home)), keeper());
        assert!(known_as(&root, None).is_err());
        assert!(plain("github-copilot") && plain("openai.v1_2"));
        assert!(!plain("--x") && !plain("a/b") && !plain("a b") && !plain(""));
    }

    #[test]
    fn no_vault_in_agent_json_is_not_configured_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle(dir.path(), "loner", None);
        let found = one(check(&bundle, &creds(), Ok("loner".into()), not_asked));
        assert_eq!(found.code, NOT_CONFIGURED);
        assert_eq!(
            found.actor,
            RepairActor::HumanChoice,
            "a new vault is the owner's call"
        );
        assert!(found.message.contains("agent.json names no vault"));
        assert!(!found.message.contains("no copy"));
        assert!(found.repair.contains("ouro vault create --agent loner"));
    }

    #[test]
    fn a_read_only_provider_vault_clears_custody_without_a_local_token() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let reader = creds().with_provider_vault(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Some(zeroize::Zeroizing::new("synthetic-vault-copy".into())))
        }));
        let status = reader.status("github-copilot", false);
        assert_eq!(status.source, Some(ouro_daemon::CredentialSource::Vault));
        let (findings, readable) = check_with_readable(&bundle, &reader, keeper(), not_asked);
        assert!(findings.is_empty());
        assert_eq!(readable, ["github-copilot"]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            reader
                .store("github-copilot", "synthetic-local-copy")
                .unwrap(),
            ouro_daemon::CredentialSource::Keychain
        );
    }

    #[test]
    fn a_refused_provider_read_is_unknown_not_missing_or_readable() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let reader = creds().with_provider_vault(Arc::new(|| Err("fixture refusal".into())));
        let (findings, readable) = check_with_readable(&bundle, &reader, keeper(), not_asked);
        let found = one(findings);
        assert_eq!(found.code, UNKNOWN);
        assert!(found.message.ends_with("is unknown: fixture refusal"));
        assert!(readable.is_empty());
    }

    #[test]
    fn a_vault_v2_reads_answers_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let vault = Arc::new(MemoryVaultBackend::new());
        let reader = creds().with_vault(vault.clone() as Arc<dyn VaultSecretBackend>);

        let absent = one(check(&bundle, &reader, keeper(), not_asked));
        assert_eq!(absent.code, ABSENT);
        assert!(absent.message.contains("the vault v2 reads"));

        vault
            .set_secret("providers/github-copilot", "apiKey", "synthetic-copy")
            .unwrap();
        assert!(
            check(&bundle, &reader, keeper(), not_asked).is_empty(),
            "readable"
        );

        let refused = one(check(
            &bundle,
            &creds().with_vault(Arc::new(RefusingVault)),
            keeper(),
            not_asked,
        ));
        assert_eq!(refused.code, UNKNOWN);
        assert!(!format!("{refused:?}").contains("synthetic refusal"));
    }

    #[test]
    fn only_one_clear_answer_about_the_item_reads_as_present_or_missing() {
        let item = "providers/github-copilot";
        let answer = |rest: &str| {
            format!(
                "agent: keeper\nitem: vault:keeper:{item}\n{rest}\nsecret values were not printed\n"
            )
        };
        assert_eq!(
            present(&answer("status: present"), "keeper", item),
            Some(true)
        );
        assert_eq!(
            present(
                &answer("status: missing").replace('\n', "\r\n"),
                "keeper",
                item
            ),
            Some(false)
        );
        for unclear in [
            answer("status: unknown"),
            answer("status: present\nstatus: missing"),
            answer("status: missing\nstatus: missing"),
            answer(""),
            answer("item: vault:keeper:providers/anthropic\nstatus: missing"),
            answer("item:vault:keeper:providers/github-copilot\nstatus: missing"),
            answer("agent: other\nstatus: missing"),
            answer("status: missing").replace("keeper:providers", "other:providers"),
            answer("status: missing").replace("agent: keeper", "agent: other"),
            "status: missing\n".to_string(),
            String::new(),
        ] {
            assert_eq!(present(&unclear, "keeper", item), None, "{unclear:?}");
        }
    }

    /// Writes the fake from a child process. A file this process held open for writing, even for
    /// a moment, can be inherited by a child another test thread is starting, and Linux refuses
    /// to run a file any process holds open for writing (ETXTBSY).
    #[cfg(unix)]
    fn fake_ouro(dir: &Path, script: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("ouro");
        let written = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(format!("#!/bin/sh\n{script}"))
            .arg(&path)
            .status()
            .unwrap();
        assert!(written.success(), "{written}");
        path
    }

    #[cfg(unix)]
    #[test]
    fn only_an_installed_ouro_outside_every_bundle_is_run() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bundle = vaulted(&home.join("AgentBundles"));
        let other = vaulted(&home.join("AgentBundles/nested"));
        let installed = home.join(".ouro-cli/bin/ouro");
        let refuse = |why: &str| {
            let said = trusted_ouro(&home, bundle.root()).unwrap_err();
            assert!(said.contains(why), "{said}");
        };
        refuse("isn't installed");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        symlink(home.join("gone"), &installed).unwrap();
        refuse("can't be resolved");
        std::fs::remove_file(&installed).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        refuse("isn't a file");
        std::fs::remove_dir(&installed).unwrap();
        for planted in [
            fake_ouro(&bundle.root().join("bin"), "true"),
            fake_ouro(&other.root().join("bin"), "true"),
            fake_ouro(&dir.path().join("loose.ouro"), "true"),
        ] {
            symlink(&planted, &installed).unwrap();
            refuse("resolves into an agent bundle");
            std::fs::remove_file(&installed).unwrap();
        }
        let real = fake_ouro(&home.join(".ouro-cli/lib"), "true");
        symlink(&real, &installed).unwrap();
        assert_eq!(
            trusted_ouro(&home, bundle.root()).unwrap(),
            real.canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_installed_ouro_is_asked_about_one_item_and_nothing_it_prints_is_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bundle = vaulted(&home.join("AgentBundles"));
        let bin = home.join(".ouro-cli/bin");
        let args = bin.join("args");
        fake_ouro(
            &bin,
            &format!(
                "echo \"$@\" > '{}'\necho 'sk-synthetic-stderr' >&2\nprintf 'agent: keeper\\nitem: vault:keeper:providers/github-copilot\\nstatus: present\\nusername: owner@synthetic.invalid\\nsecret values were not printed\\n'",
                args.display()
            ),
        );
        let ouro = trusted_ouro(&home, bundle.root()).unwrap();
        let soon = Instant::now() + VAULT_ASK_LIMIT;
        let known = known_as(bundle.root(), Some(&home));
        let found = format!(
            "{:?}",
            check(&bundle, &creds(), known, |agent, provider| {
                item_status(&ouro, agent, provider, soon).map_err(|why| Unasked {
                    why,
                    fix: see_why(agent, provider),
                })
            })
        );
        assert!(found.contains(BACKUP_ONLY), "{found}");
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            "vault item status --agent keeper --item providers/github-copilot"
        );
        for private in ["owner@synthetic.invalid", "sk-synthetic-stderr"] {
            assert!(!found.contains(private), "{found}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_ouro_that_refuses_stalls_is_missing_or_mumbles_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let soon = || Instant::now() + VAULT_ASK_LIMIT;
        let refusing = fake_ouro(
            &dir.path().join("refusing"),
            "echo 'status: missing'\necho 'vault locked: sk-synthetic-refusal' >&2\nexit 3",
        );
        assert_eq!(
            item_status(&refusing, "keeper", "github-copilot", soon()).unwrap_err(),
            "`ouro vault item status` refused or failed (exit code 3)"
        );
        let mumbling = fake_ouro(
            &dir.path().join("mumbling"),
            "echo 'status: missing (sk-synthetic-output)'",
        );
        assert_eq!(
            item_status(&mumbling, "keeper", "github-copilot", soon()).unwrap_err(),
            "`ouro vault item status` gave an answer doctor can't read"
        );
        let stalled = fake_ouro(&dir.path().join("stalled"), "exec sleep 10");
        let past = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            item_status(&stalled, "keeper", "github-copilot", past).unwrap_err(),
            "`ouro vault item status` gave no answer within the probe's 30 s"
        );
        let missing = dir.path().join("missing/ouro");
        assert_eq!(
            item_status(&missing, "keeper", "github-copilot", soon()).unwrap_err(),
            "`ouro` isn't installed here"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_ouro_that_cant_start_is_never_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let soon = || Instant::now() + VAULT_ASK_LIMIT;
        let start = "`ouro vault item status` couldn't start";
        let unrunnable = dir.path().join("unrunnable");
        std::fs::write(&unrunnable, "#!/bin/sh\nexit 0\n").unwrap();
        assert_eq!(
            item_status(&unrunnable, "keeper", "github-copilot", soon()).unwrap_err(),
            start
        );
        // An `ouro` still being written, as during an update: Linux won't run it.
        #[cfg(target_os = "linux")]
        {
            let busy = fake_ouro(&dir.path().join("busy"), "exit 0");
            let _writer = std::fs::OpenOptions::new()
                .append(true)
                .open(&busy)
                .unwrap();
            assert_eq!(
                item_status(&busy, "keeper", "github-copilot", soon()).unwrap_err(),
                start
            );
        }
    }
}
