//! `ouro-v2 doctor --probe`'s custody findings: for each provider a lane uses, whether its
//! credential has a copy in the agent's vault, and whether v2 can read that copy.
//!
//! A finding claims only what was checked:
//! - **readable**: v2 read a copy from the agent's vault.
//! - **backup only** (`custody_provider_backup_only`): the agent's vault holds the provider's
//!   item, but v2 doesn't read that provider from it. That proves the backup, not a copy on this
//!   machine.
//! - **absent** (`custody_provider_not_backed_up`): the vault was asked and holds no copy.
//! - **not configured** (`custody_provider_vault_not_configured`): agent.json names no vault.
//!   That says nothing about copies elsewhere.
//! - **unknown** (`custody_provider_backup_unknown`): the vault couldn't be asked, or its answer
//!   couldn't be read; the finding says which, never what was printed.
//!
//! For a provider v2 doesn't read from the vault, doctor looks only at whether the item is there.
//! The vault is opened only for the bundle `ouro` knows by its folder, `~/AgentBundles/<name>.ouro`,
//! and only that bundle's findings name `ouro` commands. None of this can bring a lost credential
//! back.

use ouro_daemon::Daemon;
use ouro_daemon::credentials::{CredentialError, CredentialManager, SECOND_COPILOT};
use ouro_mind::{Bundle, Diagnostic, LaneName, RepairActor, Severity};
use ouro_vault::{AgentVault, SignIn, Standing};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

const BACKUP_ONLY: &str = "custody_provider_backup_only";
const ABSENT: &str = "custody_provider_not_backed_up";
const NOT_CONFIGURED: &str = "custody_provider_vault_not_configured";
const UNKNOWN: &str = "custody_provider_backup_unknown";

/// For every vault ask in one probe together.
// 30 s: drain worker 12-22, a vault sign-in and sync answers in seconds, and a remote `--probe` has 90 s for this and its live model calls; guess, not measured
const VAULT_ASK_LIMIT: Duration = Duration::from_secs(30);

/// What the probe found: findings, the providers whose copy v2 read, and [`sign_ins`].
pub(crate) fn probe(daemon: &Daemon) -> (Vec<Diagnostic>, Vec<String>, Value) {
    let bundle = daemon.bundle();
    let home = ouro_mind::user_home_dir();
    let deadline = Instant::now() + VAULT_ASK_LIMIT;
    let known = known_as(bundle.root(), home.as_deref());
    let vault = AgentVault::of(bundle.root());
    let (mut found, readable) =
        check_with_readable(bundle, daemon.credentials(), known, |provider| {
            let vault = vault.as_ref().ok_or("doctor couldn't find the vault")?;
            in_vault(vault, provider, deadline)
        });
    let listed = SignIn::listed(bundle.root());
    let mut standing = Value::Null;
    if let Some(vault) = vault.filter(|_| cfg!(target_os = "macos") && !listed.is_empty()) {
        let left = deadline.saturating_duration_since(Instant::now());
        let ours = listed.clone();
        let told = ouro_core::turn::local_machine_id()
            .map_err(|e| e.to_string())
            .and_then(|machine| {
                vault
                    .within(left, move |v| Standing::of(v, &machine, &ours))
                    .map_err(|e| e.to_string())
            })
            .unwrap_or_else(|why| vec![Standing::Unknown(why); listed.len()]);
        let (value, finding) = sign_ins(&listed, &told);
        standing = value;
        found.extend(finding);
    }
    (found, readable, standing)
}

/// Where the sign-ins `vault.keychain` lists stand on this machine, by name, and a finding when
/// one of them wouldn't come back.
fn sign_ins(listed: &[SignIn], told: &[Standing]) -> (Value, Option<Diagnostic>) {
    let named = |which: &dyn Fn(&Standing) -> bool| -> Vec<String> {
        let these = listed.iter().zip(told).filter(|(_, at)| which(at));
        these
            .map(|(one, _)| match one.account.as_str() {
                "" => one.service.clone(),
                account => format!("{} ({account})", one.service),
            })
            .collect()
    };
    let not_kept = named(&|at| *at == Standing::NotKept);
    let unknown = named(&|at| matches!(at, Standing::Unknown(_)));
    let why = told.iter().find_map(|at| match at {
        Standing::Unknown(why) => Some(why),
        _ => None,
    });
    let mut wrong = Vec::new();
    if !not_kept.is_empty() {
        wrong.push(format!(
            "no copy in the agent's vault, so a replaced login keychain signs these tools out: {}",
            not_kept.join(", ")
        ));
    }
    if let Some(why) = why {
        wrong.push(format!("can't tell for {}: {why}", unknown.join(", ")));
    }
    let finding = (!wrong.is_empty()).then(|| {
        Diagnostic::new(
            Severity::Error,
            "custody_sign_ins_not_kept",
            format!("tools' sign-ins: {}", wrong.join("; ")),
            RepairActor::AgentRunnable,
            "the running daemon copies a new sign-in within a minute; if this stays, `sign_ins_not_kept` in its log says why",
        )
    });
    let value = json!({
        "kept": named(&|at| *at == Standing::Kept),
        "signed_out": named(&|at| *at == Standing::SignedOut),
        "never_found": named(&|at| *at == Standing::NeverFound),
    });
    (value, finding)
}

/// Whether the vault has `provider`'s item, or why that can't be told before `deadline`.
fn in_vault(vault: &AgentVault, provider: &str, deadline: Instant) -> Result<bool, String> {
    let item = format!("providers/{provider}");
    let left = deadline.saturating_duration_since(Instant::now());
    Ok(vault.within(left, move |v| v.item(&item))?.is_some())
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

#[cfg(test)]
fn check(
    bundle: &Bundle,
    creds: &CredentialManager,
    known: Result<String, String>,
    ask: impl FnMut(&str) -> Result<bool, String>,
) -> Vec<Diagnostic> {
    check_with_readable(bundle, creds, known, ask).0
}

/// Findings and confirmed reads for the bundle's lane providers. Only `known` bundles may
/// use `ask` to check a backup v2 cannot read.
fn check_with_readable(
    bundle: &Bundle,
    creds: &CredentialManager,
    known: Result<String, String>,
    mut ask: impl FnMut(&str) -> Result<bool, String>,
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
    let second = (providers.contains("github-copilot")
        && creds.status(SECOND_COPILOT, false).configured)
        .then(|| SECOND_COPILOT.to_string());
    let configured = agent.vault.email.is_some();
    let findings = providers
        .into_iter()
        .chain(second)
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
                        if !ouro_daemon::providers::OURO_PROVIDERS.contains(&p.as_str())
                            && ouro_daemon::credentials::vault_provider(&p).is_some() {
                            let agent = known.as_deref().unwrap_or(&agent.name);
                            let agent = ouro_core::ouro_cli::shell_word(agent);
                            format!(
                                "store it again, which saves a copy: {}",
                                ouro_daemon::providers::sign_in(&agent, &p)
                            )
                        } else if creds.vault_connected() {
                            format!(
                                "the owner gives the credential to `ouro-v2 auth --bundle {} --provider {p} --credential-stdin`, which stores it in that vault",
                                ouro_core::ouro_cli::shell_word(&bundle.root().to_string_lossy())
                            )
                        } else if let Ok(name) = &known {
                            format!("save `{p}` to this agent's vault: `ouro auth --agent {name} --provider {p}`")
                        } else {
                            format!("save `{p}` to this agent's vault")
                        },
                    ),
                    Err(e) => (
                        UNKNOWN,
                        match e {
                            // The reader's own words, which never hold what the server said.
                            CredentialError::Backend { detail, .. } if !creds.vault_connected() => format!(
                                "whether the agent's vault holds the `{p}` credential is unknown: {detail}"
                            ),
                            _ => format!(
                                "v2 couldn't read the agent's vault, so whether it holds the `{p}` credential is unknown"
                            ),
                        },
                        RepairActor::AgentRunnable,
                        match &known {
                            Ok(name) if !creds.vault_connected() => format!(
                                "fix what that says, under the account running the copy (a locked vault opens with `ouro vault unlock --agent {name}`), then run `ouro-v2 doctor --probe` again"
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
                match known.as_ref().map(|name| (name, ask(&p))) {
                    Ok((name, Ok(true))) => (
                        BACKUP_ONLY,
                        format!(
                            "the agent's vault holds a copy of the `{p}` credential (`providers/{p}`), but v2 doesn't read that provider's from there: if this machine has no copy v2 can read, or loses it, the lane stops until someone puts one back"
                        ),
                        RepairActor::AgentRunnable,
                        format!(
                            "check that this machine's copy works with `ouro auth verify --agent {name} --provider {p}`; if it doesn't, `ouro auth --agent {name} --provider {p}` puts one back. This clears once ouro-v2 reads `{p}` from the vault (ourostack/ouroboros#3017)"
                        ),
                    ),
                    Ok((name, Ok(false))) => (
                        ABSENT,
                        format!(
                            "the `{p}` credential has no copy in the agent's vault: `providers/{p}` is missing"
                        ),
                        RepairActor::HumanRequired,
                        format!(
                            "the owner signs in with `ouro auth --agent {name} --provider {p}`, which stores the credential in the vault"
                        ),
                    ),
                    Ok((name, Err(why))) => (
                        UNKNOWN,
                        format!(
                            "whether the agent's vault holds the `{p}` credential is unknown: {why}"
                        ),
                        RepairActor::AgentRunnable,
                        see_why(name, &p),
                    ),
                    Err(why) => (
                        UNKNOWN,
                        format!(
                            "whether the agent's vault holds the `{p}` credential is unknown: {why}"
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ouro_core::redact::SecretRedactor;
    use ouro_daemon::credentials::{MemoryKeychain, MemoryVaultBackend, VaultSecretBackend};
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

    #[test]
    fn a_second_sign_in_without_a_vault_copy_is_found_too() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let creds = creds().with_provider_vault(Arc::new(|name: &str| {
            Ok((name == "github-copilot").then(|| "gho_first_0123456789".to_string().into()))
        }));
        assert!(check(&bundle, &creds, keeper(), |_| Ok(true)).is_empty());
        creds
            .store(SECOND_COPILOT, "ghu_second_0123456789")
            .unwrap();
        let found = check(&bundle, &creds, keeper(), |_| Ok(true));
        let [found] = &found[..] else {
            panic!("{found:?}")
        };
        assert_eq!(found.code, ABSENT);
        assert!(found.message.contains(SECOND_COPILOT), "{found:?}");
        assert!(
            found
                .repair
                .contains("--agent keeper --provider github-copilot --second"),
            "{found:?}"
        );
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

    fn not_asked(_: &str) -> Result<bool, String> {
        panic!("doctor must not look for the item here")
    }

    #[test]
    fn without_a_vault_reader_the_agents_vault_says_backup_only_absent_or_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let asked = std::cell::RefCell::new(Vec::new());
        let answer = |a: Result<bool, String>| {
            let asked = &asked;
            move |provider: &str| {
                asked.borrow_mut().push(provider.to_string());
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
            answer(Err("the vault did not answer in time".into())),
        ));
        assert_eq!(unknown.code, UNKNOWN);
        assert_eq!(unknown.actor, RepairActor::AgentRunnable);
        assert!(
            unknown
                .message
                .ends_with("is unknown: the vault did not answer in time")
        );
        assert_eq!(unknown.repair, see_why("keeper", "github-copilot"));
        assert_eq!(*asked.borrow(), ["github-copilot"; 3]);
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
        let reader = creds().with_provider_vault(Arc::new(move |name: &str| {
            if name != "github-copilot" {
                return Ok(None);
            }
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
        let reader = creds().with_provider_vault(Arc::new(|_: &str| Err("fixture refusal".into())));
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
        assert!(!absent.repair.contains("<bundle>"), "{}", absent.repair);
        assert!(
            absent.repair.contains(&ouro_core::ouro_cli::shell_word(
                &bundle.root().to_string_lossy()
            )),
            "{}",
            absent.repair
        );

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
    fn an_item_is_there_missing_or_unknown_and_nothing_in_it_is_repeated() {
        let home = tempfile::tempdir().unwrap();
        let server = ouro_vault::stand_in::StandIn::start("keeper@ouro.bot", "open sesame");
        let vault = server.vault(home.path(), "keeper");
        let ask = |limit| in_vault(&vault, "anthropic", Instant::now() + limit);
        assert_eq!(ask(VAULT_ASK_LIMIT), Ok(false));
        server.put(
            "providers/anthropic",
            "owner@synthetic.invalid",
            "synthetic",
        );
        assert_eq!(ask(VAULT_ASK_LIMIT), Ok(true));
        assert_eq!(
            ask(Duration::ZERO).unwrap_err(),
            "the vault did not answer in time"
        );
    }

    #[test]
    fn a_listed_sign_in_without_a_copy_is_red_and_one_never_found_is_not() {
        let one = |service: &str, account: &str| SignIn {
            service: service.into(),
            account: account.into(),
        };
        let listed = [one("gh", "ada"), one("hey", ""), one("typo", "x")];
        use Standing::*;
        let (value, finding) = sign_ins(&listed, &[Kept, SignedOut, NeverFound]);
        assert_eq!(
            value,
            json!({"kept": ["gh (ada)"], "signed_out": ["hey"], "never_found": ["typo (x)"]})
        );
        assert!(finding.is_none());
        let told = [NotKept, Unknown("no answer".into()), Kept];
        let said = sign_ins(&listed, &told).1.unwrap().message;
        assert!(said.contains("signs these tools out: gh (ada)"), "{said}");
        assert!(said.contains("can't tell for hey: no answer"), "{said}");
    }
}
