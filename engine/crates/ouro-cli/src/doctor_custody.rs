//! `ouro-v2 doctor --probe`'s custody findings: for each provider a lane uses, whether its
//! credential has a copy in the agent's vault, and whether v2 can read that copy.
//!
//! A finding claims only what was checked:
//! - **readable**: the vault v2 reads holds a copy. No finding.
//! - **backup only** (`custody_provider_backup_only`): v2 reads no vault yet, so it has only this
//!   machine's copy, but the agent's vault holds the provider's item.
//! - **absent** (`custody_provider_not_backed_up`): the vault was asked and holds no copy.
//! - **not configured** (`custody_provider_vault_not_configured`): agent.json names no vault.
//!   That says nothing about copies elsewhere.
//! - **unknown** (`custody_provider_backup_unknown`): the vault couldn't be asked, or its answer
//!   couldn't be read; the finding says which, never what was printed.
//!
//! While v2 reads no vault itself, the vault is asked with `ouro vault item status`, which says
//! whether an item is there and never prints a value, as the copies fetch their key with `ouro`
//! (`heart::copies`). None of this can bring a lost credential back: it reads no value.

use ouro_daemon::Daemon;
use ouro_daemon::credentials::{CredentialManager, output_by};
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

pub(crate) fn findings(daemon: &Daemon) -> Vec<Diagnostic> {
    let bundle = daemon.bundle();
    let home = ouro_mind::user_home_dir();
    let deadline = Instant::now() + VAULT_ASK_LIMIT;
    check(bundle, daemon.credentials(), |agent, provider| {
        ask_ouro(bundle.root(), home.as_deref(), agent, provider, deadline)
    })
}

/// Why the vault couldn't say, and what to run about it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unasked {
    why: String,
    fix: String,
}

/// The findings for `bundle`'s lane providers. `ask` says whether the agent's vault holds a
/// provider's item; it runs only when v2 reads no vault itself and agent.json names one.
fn check(
    bundle: &Bundle,
    creds: &CredentialManager,
    mut ask: impl FnMut(&str, &str) -> Result<bool, Unasked>,
) -> Vec<Diagnostic> {
    let agent = &bundle.agent;
    // `ouro` knows an agent by its folder.
    let name = bundle
        .root()
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".ouro"))
        .map_or_else(|| agent.name.clone(), str::to_string);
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
    let connected = creds.vault_connected();
    let configured = agent.vault.email.is_some();
    let see_why = |p: &str| {
        format!(
            "run `ouro vault item status --agent {name} --item providers/{p}` to see why, then `ouro-v2 doctor --probe` again"
        )
    };
    providers
        .into_iter()
        .filter_map(|p| {
            let (code, message, actor, repair) = if connected {
                match creds.provider_has_vault_copy(&p) {
                    Ok(true) => return None,
                    Ok(false) => (
                        ABSENT,
                        format!("the `{p}` credential has no copy in the vault v2 reads"),
                        RepairActor::HumanRequired,
                        format!(
                            "the owner gives the credential to `ouro-v2 auth --bundle <bundle> --provider {p} --credential-stdin`, which stores it in that vault"
                        ),
                    ),
                    Err(_) => (
                        UNKNOWN,
                        format!(
                            "v2 couldn't read the agent's vault, so whether it holds the `{p}` credential is unknown"
                        ),
                        RepairActor::AgentRunnable,
                        see_why(&p),
                    ),
                }
            } else if !configured {
                (
                    NOT_CONFIGURED,
                    format!(
                        "the `{p}` credential can't be backed up to a vault: agent.json names no vault for this agent"
                    ),
                    RepairActor::HumanChoice,
                    format!(
                        "the owner decides whether this agent gets a vault; `ouro vault create --agent {name}` makes one"
                    ),
                )
            } else {
                match ask(&name, &p) {
                    Ok(true) => (
                        BACKUP_ONLY,
                        format!(
                            "v2 can't read the agent's vault yet, so it has only this machine's copy of the `{p}` credential. The vault holds one (`providers/{p}`), but if this machine loses its copy the lane stops until someone puts it back"
                        ),
                        RepairActor::AgentRunnable,
                        format!(
                            "confirm the vault's copy still works with `ouro auth verify --agent {name} --provider {p}`; this clears once ouro-v2 reads the vault itself (ourostack/ouroboros#3017)"
                        ),
                    ),
                    Ok(false) => (
                        ABSENT,
                        format!(
                            "the `{p}` credential has no copy in the agent's vault: `ouro vault item status` says `providers/{p}` is missing"
                        ),
                        RepairActor::HumanRequired,
                        format!(
                            "the owner signs in with `ouro auth --agent {name} --provider {p}`, which stores the credential in the vault"
                        ),
                    ),
                    Err(unasked) => (
                        UNKNOWN,
                        format!(
                            "v2 can't read the agent's vault yet, and whether it holds the `{p}` credential is unknown: {}",
                            unasked.why
                        ),
                        RepairActor::AgentRunnable,
                        unasked.fix,
                    ),
                }
            };
            Some(Diagnostic::new(Severity::Error, code, message, actor, repair))
        })
        .collect()
}

/// Asks `ouro` whether `agent`'s vault holds `providers/<provider>`, when `bundle` is the one
/// `ouro` knows by that name.
fn ask_ouro(
    bundle: &Path,
    home: Option<&Path>,
    agent: &str,
    provider: &str,
    deadline: Instant,
) -> Result<bool, Unasked> {
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    let Some(home) = home.filter(|h| {
        same(
            &h.join("AgentBundles").join(format!("{agent}.ouro")),
            bundle,
        )
    }) else {
        return Err(Unasked {
            why: format!(
                "`ouro` knows the agent only as `~/AgentBundles/{agent}.ouro`, and this bundle is elsewhere"
            ),
            fix: format!("run `ouro-v2 doctor --probe --bundle ~/AgentBundles/{agent}.ouro`"),
        });
    };
    let installed = home.join(".ouro-cli/bin/ouro");
    let ouro = if installed.exists() {
        installed
    } else {
        PathBuf::from("ouro")
    };
    item_status(&ouro, agent, provider, deadline).map_err(|why| Unasked {
        why,
        fix: format!(
            "run `ouro vault item status --agent {agent} --item providers/{provider}` to see why, then `ouro-v2 doctor --probe` again"
        ),
    })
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
        return Err(match out.status.code() {
            Some(code) => format!("{asked} refused or failed (exit code {code})"),
            None => format!("{asked} was stopped"),
        });
    }
    present(&String::from_utf8_lossy(&out.stdout), agent, &item)
        .ok_or_else(|| format!("{asked} gave an answer doctor can't read"))
}

/// Whether `ouro vault item status`'s answer says `item` is present: `None` unless it names that
/// item once and says `present` or `missing` once.
fn present(stdout: &str, agent: &str, item: &str) -> Option<bool> {
    let lines: Vec<&str> = stdout.lines().map(str::trim_end).collect();
    let named = format!("item: vault:{agent}:{item}");
    if lines.iter().filter(|l| **l == named).count() != 1 {
        return None;
    }
    let mut said = lines.iter().filter_map(|l| l.strip_prefix("status: "));
    let status = said.next()?;
    if said.next().is_some() {
        return None;
    }
    match status {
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

    fn creds() -> CredentialManager {
        CredentialManager::new("keeper", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(MemoryKeychain::new()))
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

        let backup = one(check(&bundle, &creds(), answer(Ok(true))));
        assert_eq!(backup.code, BACKUP_ONLY);
        assert_eq!(backup.actor, RepairActor::AgentRunnable);
        assert!(backup.message.contains("only this machine's copy"));
        assert!(
            backup
                .repair
                .contains("ouro auth verify --agent keeper --provider github-copilot")
        );

        let absent = one(check(&bundle, &creds(), answer(Ok(false))));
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
    fn no_vault_in_agent_json_is_not_configured_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle(dir.path(), "loner", None);
        let found = one(check(&bundle, &creds(), not_asked));
        assert_eq!(found.code, NOT_CONFIGURED);
        assert_eq!(
            found.actor,
            RepairActor::HumanChoice,
            "a new vault is the owner's call"
        );
        assert!(found.message.contains("agent.json names no vault"));
        assert!(!found.message.contains("no copy"));
    }

    #[test]
    fn a_vault_v2_reads_answers_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let vault = Arc::new(MemoryVaultBackend::new());
        let reader = creds().with_vault(vault.clone() as Arc<dyn VaultSecretBackend>);

        let absent = one(check(&bundle, &reader, not_asked));
        assert_eq!(absent.code, ABSENT);
        assert!(absent.message.contains("the vault v2 reads"));

        vault
            .set_secret("providers/github-copilot", "apiKey", "synthetic-copy")
            .unwrap();
        assert!(check(&bundle, &reader, not_asked).is_empty(), "readable");

        let refused = one(check(
            &bundle,
            &creds().with_vault(Arc::new(RefusingVault)),
            not_asked,
        ));
        assert_eq!(refused.code, UNKNOWN);
        assert!(!format!("{refused:?}").contains("synthetic refusal"));
    }

    #[test]
    fn only_one_clear_answer_about_the_item_reads_as_present_or_missing() {
        let item = "providers/github-copilot";
        let answer = |status: &str| {
            format!(
                "agent: keeper\nitem: vault:keeper:{item}\n{status}\nsecret values were not printed\n"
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
            answer("status: missing").replace("keeper:providers", "other:providers"),
            "status: missing\n".to_string(),
            String::new(),
        ] {
            assert_eq!(present(&unclear, "keeper", item), None, "{unclear:?}");
        }
    }

    #[test]
    fn ouro_is_asked_only_for_the_bundle_it_knows_by_that_name() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = vaulted(dir.path());
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("AgentBundles")).unwrap();
        let soon = Instant::now() + VAULT_ASK_LIMIT;
        let unasked = ask_ouro(
            elsewhere.root(),
            Some(&home),
            "keeper",
            "github-copilot",
            soon,
        )
        .unwrap_err();
        assert!(unasked.why.contains("this bundle is elsewhere"));
        assert!(unasked.fix.contains("--bundle ~/AgentBundles/keeper.ouro"));
        let none = ask_ouro(elsewhere.root(), None, "keeper", "github-copilot", soon).unwrap_err();
        assert_eq!(none, unasked);
    }

    #[cfg(unix)]
    fn fake_ouro(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("ouro");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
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
        let soon = Instant::now() + VAULT_ASK_LIMIT;
        assert_eq!(
            ask_ouro(bundle.root(), Some(&home), "keeper", "github-copilot", soon),
            Ok(true)
        );
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            "vault item status --agent keeper --item providers/github-copilot"
        );
        let found = format!(
            "{:?}",
            check(&bundle, &creds(), |agent, provider| {
                ask_ouro(bundle.root(), Some(&home), agent, provider, soon)
            })
        );
        assert!(found.contains(BACKUP_ONLY), "{found}");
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
}
