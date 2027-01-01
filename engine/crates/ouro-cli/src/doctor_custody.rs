//! `ouro-v2 doctor --probe`'s custody findings: for each provider a lane uses, whether its
//! credential has a copy in the agent's vault, and whether v2 can read that copy.
//!
//! A finding claims only what was checked:
//! - **readable**: v2 read a copy. For Copilot, only a live model listing with that
//!   copy verifies it. A refusal is red; an inconclusive check is unproven.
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
use ouro_daemon::credentials::{
    BackupStatus, CredentialError, CredentialManager, SECOND_COPILOT, VaultCopy,
};
use ouro_mind::{Bundle, Diagnostic, LaneName, RepairActor, Severity};
use ouro_providers::BuildContext;
use ouro_vault::{AgentVault, SignIn, Standing};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

const BACKUP_ONLY: &str = "custody_provider_backup_only";
const ABSENT: &str = "custody_provider_not_backed_up";
const NOT_CONFIGURED: &str = "custody_provider_vault_not_configured";
const UNKNOWN: &str = "custody_provider_backup_unknown";
const REFUSED: &str = "custody_provider_backup_refused";

/// For every vault ask in one probe together.
// 30 s: drain worker 12-22, a vault sign-in and sync answers in seconds, and a remote `--probe` has 90 s for this and its live model calls; guess, not measured
const VAULT_ASK_LIMIT: Duration = Duration::from_secs(30);

pub(crate) fn probe(daemon: &Daemon, ctx: &BuildContext, data: &mut Value) -> Vec<Diagnostic> {
    let bundle = daemon.bundle();
    let home = ouro_mind::user_home_dir();
    let deadline = Instant::now() + VAULT_ASK_LIMIT;
    let known = known_as(bundle.root(), home.as_deref());
    let vault = AgentVault::of(bundle.root());
    let listed = SignIn::listed(bundle.root());
    let mut sign_in_finding = None;
    data["tool_sign_ins"] = Value::Null;
    if let Some(vault) = vault
        .as_ref()
        .filter(|_| cfg!(target_os = "macos") && !listed.is_empty())
    {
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
        data["tool_sign_ins"] = value;
        sign_in_finding = finding;
    }
    let mut found = check_copies(data, bundle, daemon.credentials(), ctx, known, |provider| {
        let vault = vault.as_ref().ok_or("doctor couldn't find the vault")?;
        in_vault(vault, provider, deadline)
    });
    found.extend(sign_in_finding);
    found
}

/// Which problem a backup has. Each is its own, so an agent that knows a backup couldn't be read
/// is still told when it turns out refused.
pub(crate) fn backup_problem(d: &Value) -> Option<String> {
    let which = match d["code"].as_str()? {
        UNKNOWN => "",
        REFUSED => " refused",
        ABSENT => " missing",
        BACKUP_ONLY => " untested",
        NOT_CONFIGURED => " without a vault",
        _ => return None,
    };
    let provider = d["message"].as_str()?.split('`').nth(1)?;
    Some(format!("`{provider}` vault backup{which}"))
}

/// The [`backup_problem`] an older version told of only in words, before 2026-12-28, so an agent
/// isn't told the same thing twice, nor that it cleared, when doctor is updated.
pub(crate) fn backup_problem_said(says: &str) -> Option<String> {
    let provider = says.split('`').nth(1)?;
    let (before, after) = says.split_once(&format!("`{provider}`"))?;
    let which = match before {
        "whether the agent's vault holds the "
        | "v2 couldn't read the agent's vault, so whether it holds the " => "",
        "the agent's vault holds a copy of the " => " untested",
        "the " if after.starts_with(" credential has no copy in ") => " missing",
        "the " if after.starts_with(" credential can't be backed up ") => " without a vault",
        _ => return None,
    };
    Some(format!("`{provider}` vault backup{which}"))
}

/// Whether a backup with the problem `now` may still have the one it was `told` of. An unread
/// vault settles only that there is one. An untested backup may still be refused, but it isn't missing.
pub(crate) fn may_still_be(now: &str, told: &str) -> bool {
    match now.strip_suffix(" untested") {
        Some(backup) => told.strip_suffix(" refused") == Some(backup),
        None => {
            now.ends_with(" vault backup")
                && told
                    .strip_prefix(now)
                    .is_some_and(|rest| rest.starts_with(' ') && rest != " without a vault")
        }
    }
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

/// Findings and backup health for the bundle's lane providers. Only `known` bundles may
/// use `ask` to check a backup v2 cannot read.
fn check_copies(
    data: &mut Value,
    bundle: &Bundle,
    creds: &CredentialManager,
    ctx: &BuildContext,
    known: Result<String, String>,
    mut ask: impl FnMut(&str) -> Result<bool, String>,
) -> Vec<Diagnostic> {
    let mut copies = BTreeMap::new();
    let mut readable = Vec::new();
    let agent = &bundle.agent;
    let mut providers: BTreeSet<String> = [LaneName::Outward, LaneName::Inner]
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
    if providers.contains("github-copilot")
        && (creds.vault_reads_provider(SECOND_COPILOT)
            || creds.status(SECOND_COPILOT, false).configured)
    {
        providers.insert(SECOND_COPILOT.to_string());
    }
    // Finish deadline-bound item lookups before spending time on provider requests.
    let (items, backups): (Vec<_>, Vec<_>) = providers
        .into_iter()
        .partition(|p| !creds.vault_reads_provider(p));
    let mut first_error = None;
    let configured = agent.vault.email.is_some();
    let findings = items
        .into_iter()
        .chain(backups)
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
                let copy = creds.probe_vault_copy(&p, ctx);
                if p == "github-copilot" {
                    first_error = copy.as_ref().err().cloned();
                }
                match copy {
                    Ok(Some(copy)) => {
                        readable.push(p.clone());
                        copies.insert(p.clone(), copy);
                        if copy.status != BackupStatus::Refused {
                            return None;
                        }
                        let drift = if copy.token_differs == Some(true) { "; its token differs from the one here" } else { "" };
                        let fix = if copy.token_differs == Some(true) && !creds.vault_connected() {
                            "run `ouro-v2 doctor --fix`, which saves the sign-in here over it once Copilot answers that one; if it stays red, "
                        } else {
                            ""
                        };
                        let save = match &known {
                            Ok(name) if !creds.vault_connected() => ouro_daemon::providers::sign_in(name, &p),
                            _ => format!(
                                "`ouro-v2 auth --bundle {} --provider {} --credential-stdin`",
                                ouro_core::ouro_cli::shell_word(&bundle.root().to_string_lossy()),
                                crate::named(&p)
                            ),
                        };
                        (
                            REFUSED,
                            format!("`{p}` vault backup: Copilot refused it at /models{drift}"),
                            RepairActor::HumanRequired,
                            format!("{fix}check for a newer backup before saving a working sign-in with {save}, then run `ouro-v2 doctor --probe` again"),
                        )
                    }
                    Ok(None) if p == SECOND_COPILOT && !creds.status(&p, false).configured => return None,
                    Err(e) if p == SECOND_COPILOT && first_error.as_ref() == Some(&e)
                        && !creds.status(&p, false).configured => {
                        // A vault-wide failure doesn't establish a spare, but isn't
                        // evidence that a previously refused spare recovered either.
                        data["second_backup_unread"] = json!(true);
                        return None;
                    }
                    Ok(None) => (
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
                    Ok((name, Ok(true))) => {
                        copies.insert(p.clone(), VaultCopy { status: BackupStatus::Present, token_differs: None });
                        (
                            BACKUP_ONLY,
                            format!(
                                "the `{p}` item (`providers/{p}`) is present in the agent's vault but not tested. v2 doesn't read it from there: if this machine has no copy v2 can read, or loses it, the lane stops until someone puts one back"
                            ),
                            RepairActor::AgentRunnable,
                            format!(
                                "check that this machine's copy works with `ouro auth verify --agent {name} --provider {p}`; if it doesn't, `ouro auth --agent {name} --provider {p}` puts one back. This clears once ouro-v2 reads `{p}` from the vault (ourostack/ouroboros#3017)"
                            ),
                        )
                    }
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
    if !readable.is_empty() {
        data["vault_provider_copies"] = json!(readable);
    }
    data["vault_provider_health"] = json!(copies);
    findings
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::doctor_report::{headline, lines, render};
    use ouro_core::redact::SecretRedactor;
    use ouro_daemon::credentials::{MemoryKeychain, MemoryVaultBackend, VaultSecretBackend};
    use ouro_providers::{FakeResponse, FakeTransport, TransportError};
    use std::sync::Arc;

    fn context(transport: Arc<FakeTransport>) -> BuildContext {
        BuildContext {
            transport,
            clock: Arc::new(ouro_core::ManualClock::new(1_000)),
            sink: Arc::new(ouro_core::telemetry::NullSink),
        }
    }

    fn check(
        bundle: &Bundle,
        creds: &CredentialManager,
        known: Result<String, String>,
        ask: impl FnMut(&str) -> Result<bool, String>,
    ) -> Vec<Diagnostic> {
        check_copies(
            &mut json!({}),
            bundle,
            creds,
            &context(Arc::default()),
            known,
            ask,
        )
    }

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
    fn only_the_backups_listing_can_verify_or_refuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let reader = creds().with_provider_vault(Arc::new(|name| {
            Ok((name == "github-copilot").then(|| {
                r#"{"githubToken":"backup-only","baseUrl":"https://fixture.invalid"}"#
                    .to_string()
                    .into()
            }))
        }));
        reader.store("github-copilot", "local-only").unwrap();
        let transport = Arc::new(FakeTransport::new());
        let ctx = context(transport.clone());
        let probe = |status: &str, result| {
            match result {
                Ok(response) => transport.push(response),
                Err(error) => transport.push_error(error),
            };
            let before = transport.request_count();
            let mut data = json!({});
            let found = check_copies(&mut data, &bundle, &reader, &ctx, keeper(), not_asked);
            crate::doctor_fix::add_findings(&mut data, &found);
            assert_eq!(transport.request_count(), before + 1);
            let req = transport.last_request().unwrap();
            assert_eq!(req.method, "GET");
            assert_eq!(req.url, "https://fixture.invalid/models");
            assert!(req.header("authorization") == Some("Bearer backup-only"));
            assert_eq!(
                data["vault_provider_health"]["github-copilot"]["status"],
                status
            );
            assert_eq!(
                data["vault_provider_health"]["github-copilot"]["token_differs"],
                true
            );
            let rows: Vec<_> = lines(&data)
                .into_iter()
                .filter(|l| l.area == "custody")
                .collect();
            let [line] = rows.as_slice() else {
                panic!("one custody verdict")
            };
            let printed = render("keeper", &rows).join("\n");
            for private in [
                "local-only",
                "backup-only",
                "private response",
                "fixture.invalid",
            ] {
                assert!(!data.to_string().contains(private) && !printed.contains(private));
            }
            assert!(printed.contains("differs"));
            eprintln!("{printed}");
            match status {
                "verified" => {
                    assert_eq!(headline(&rows), "all green");
                    assert!(printed.contains("listed models") && line.fix.is_none());
                }
                "refused" => {
                    assert_eq!(headline(&rows), "1 red");
                    assert_eq!(one(found).code, REFUSED);
                    assert!(printed.contains("ouro auth --agent keeper --provider github-copilot"));
                }
                _ => {
                    assert_eq!(headline(&rows), "nothing red, 1 unproven");
                    assert!(printed.contains("inconclusive") && printed.contains("retry"));
                    assert!(!printed.contains("auth") && !printed.contains("refused"));
                }
            }
            line.problem.clone()
        };
        probe(
            "verified",
            Ok(FakeResponse::new(200, r#"{"data":[{"id":"m1"}]}"#)),
        );
        let refused = probe("refused", Ok(FakeResponse::new(401, "private response")));
        for (status, body) in [
            (200, "not JSON"),
            (200, r#"{"data":[]}"#),
            (200, r#"{"data":[{"id":" "}]}"#),
            (403, "policy denied"),
            (403, "rate limit exceeded"),
            (429, "rate limited"),
            (503, "private response"),
        ] {
            // An inconclusive follow-up must not tell the owner that a refusal cleared.
            assert_eq!(
                probe("inconclusive", Ok(FakeResponse::new(status, body))),
                refused
            );
        }
        probe(
            "inconclusive",
            Err(TransportError::Timeout("private response".into())),
        );
        probe(
            "inconclusive",
            Err(TransportError::Connect("offline".into())),
        );
        assert!(reader.sign_ins(ctx.clock.now_ms()).is_empty());
        let local = reader
            .resolve("github-copilot", &Default::default())
            .unwrap();
        assert!(local.secret.as_str() == "local-only");
    }

    #[test]
    fn the_second_backup_gets_its_own_check_and_repair_advice() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let reader = creds().with_provider_vault(Arc::new(|p| {
            Ok(Some(
                if p == SECOND_COPILOT {
                    "second-backup"
                } else {
                    "gho_first_fixture"
                }
                .to_string()
                .into(),
            ))
        }));
        reader.store("github-copilot", "gho_first_fixture").unwrap();
        reader.store(SECOND_COPILOT, "second-local").unwrap();
        let transport = Arc::new(FakeTransport::new());
        transport
            .push(FakeResponse::new(401, "no exchange"))
            .push(FakeResponse::new(200, r#"{"data":[{"id":"m1"}]}"#))
            .push(FakeResponse::new(401, "refused"));
        let mut data = json!({});
        let ctx = context(transport.clone());
        let findings = check_copies(&mut data, &bundle, &reader, &ctx, keeper(), not_asked);
        let [found] = findings.as_slice() else {
            panic!("only the spare was refused")
        };
        assert_eq!(found.code, REFUSED);
        assert!(
            found
                .repair
                .contains("--provider github-copilot --second --credential-stdin")
        );
        let health = &data["vault_provider_health"];
        assert_eq!(health["github-copilot"]["status"], "verified");
        assert_eq!(health["github-copilot"]["token_differs"], false);
        assert_eq!(health[SECOND_COPILOT]["status"], "refused");
        let requests = transport.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[1].header("authorization") == Some("Bearer gho_first_fixture"));
        assert!(requests[2].header("authorization") == Some("Bearer second-backup"));
    }

    #[test]
    fn a_lost_local_spare_does_not_hide_a_refused_or_unreadable_backup() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = vaulted(dir.path());
        let check = |locked: Option<&str>, status| {
            let whole_vault = locked == Some("vault");
            let spare = locked == Some("spare");
            let gone = locked == Some("gone");
            let reader = creds().with_provider_vault(Arc::new(move |name| {
                if whole_vault {
                    return Err("the vault is locked".into());
                }
                if name == SECOND_COPILOT && spare {
                    return Err("unreadable spare".into());
                }
                if name == SECOND_COPILOT && gone {
                    return Ok(None);
                }
                Ok(Some(format!("fixture-{name}").into()))
            }));
            if gone {
                reader.store(SECOND_COPILOT, "second-local").unwrap();
            }
            let transport = Arc::new(FakeTransport::new());
            let listing = r#"{"data":[{"id":"m1"}]}"#;
            transport
                .push(FakeResponse::new(200, listing))
                .push(FakeResponse::new(status, listing));
            let mut data = json!({"lanes":{}});
            let found = check_copies(
                &mut data,
                &bundle,
                &reader,
                &context(transport),
                keeper(),
                not_asked,
            );
            crate::doctor_fix::add_findings(&mut data, &found);
            let member = crate::doctor_fleet::Member::for_self("keeper", None, None, &[]);
            let lines = lines(&data)
                .into_iter()
                .filter(|l| matches!(l.area.as_str(), "lanes" | "custody"))
                .collect();
            [(member, lines)]
        };
        let red = check(None, 401);
        let (fresh, _) = crate::doctor_tell::news(&red, &BTreeMap::new());
        assert_eq!(fresh.len(), 1);
        let key = fresh[0].0.clone();
        let told = BTreeMap::from([(key.clone(), fresh[0].2.says.clone())]);
        let unreadable = check(Some("spare"), 200);
        assert!(
            unreadable[0]
                .1
                .iter()
                .any(|l| !l.ok && l.says.contains("unreadable spare"))
        );
        let missing = check(Some("gone"), 200);
        for other in [&unreadable, &missing] {
            let (new, _) = crate::doctor_tell::news(other, &BTreeMap::new());
            let before = BTreeMap::from([(new[0].0.clone(), new[0].2.says.clone())]);
            let (refused, cleared) = crate::doctor_tell::news(&red, &before);
            assert_eq!(refused.len(), 1, "a refusal is news after {before:?}");
            assert_eq!(refused[0].0, key);
            assert_eq!(cleared, [new[0].0.clone()]);
        }
        let (new, cleared) = crate::doctor_tell::news(&missing, &told);
        assert_eq!(new.len(), 1, "a missing backup is news after a refused one");
        assert_eq!(cleared, [key.as_str()], "a removed backup isn't refused");
        let gone = BTreeMap::from([(new[0].0.clone(), new[0].2.says.clone())]);
        let locked = check(Some("vault"), 200);
        assert!(crate::doctor_tell::news(&locked, &gone).1.is_empty());
        assert_eq!(
            crate::doctor_tell::news(&check(None, 503), &gone).1.len(),
            1
        );
        for unconfirmed in [unreadable, check(Some("vault"), 200), check(None, 503)] {
            assert!(crate::doctor_tell::news(&unconfirmed, &told).1.is_empty());
        }
        assert_eq!(crate::doctor_tell::news(&check(None, 200), &told).1, [key]);
    }

    #[test]
    fn a_backup_result_settles_only_what_it_proves() {
        let holds = |now: &str, told: &str| {
            may_still_be(
                &format!("`p` vault backup{now}"),
                &format!("`p` vault backup{told}"),
            )
        };
        assert!(holds("", " refused") && holds("", " missing") && holds("", " untested"));
        assert!(!holds("", " without a vault"));
        assert!(holds(" untested", " refused") && !holds(" untested", " missing"));
        assert!(!holds(" missing", " refused") && !holds(" without a vault", " refused"));
        assert!(!may_still_be(
            "`p` vault backup",
            "`q` vault backup refused"
        ));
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

        let mut data = json!({});
        let backup = one(check_copies(
            &mut data,
            &bundle,
            &creds(),
            &context(Arc::default()),
            keeper(),
            answer(Ok(true)),
        ));
        assert_eq!(
            data["vault_provider_health"]["github-copilot"]["status"],
            "present"
        );
        assert!(data["vault_provider_copies"].is_null());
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
    fn a_readable_copy_without_a_provider_answer_is_not_verified() {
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
        let mut data = json!({});
        let findings = check_copies(
            &mut data,
            &bundle,
            &reader,
            &context(Arc::default()),
            keeper(),
            not_asked,
        );
        assert!(findings.is_empty());
        assert_eq!(data["vault_provider_copies"], json!(["github-copilot"]));
        assert_eq!(
            data["vault_provider_health"]["github-copilot"]["status"],
            "inconclusive"
        );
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
        let mut data = json!({});
        let findings = check_copies(
            &mut data,
            &bundle,
            &reader,
            &context(Arc::default()),
            keeper(),
            not_asked,
        );
        let found = one(findings);
        assert_eq!(found.code, UNKNOWN);
        assert!(found.message.ends_with("is unknown: fixture refusal"));
        assert!(data["vault_provider_copies"].is_null());
        assert_eq!(data["vault_provider_health"], json!({}));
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
