use ouro_core::policy::ApprovalAnswer;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::MemorySink;
use ouro_core::{
    CancelToken, ContentBlock, Effect, Effort, ManualClock, Message, ModelError, ModelEvent,
    ModelExecutor, ModelRequest, ModelStream, StopReason, ThinkingConfig, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::credentials::{
    CredentialError, CredentialLookup, CredentialManager, CredentialSource, KeychainBackend,
    MemoryKeychain, MemoryVaultBackend, VaultSecretBackend,
};
use ouro_daemon::{
    Daemon, DaemonError, DaemonTurnRunner, SyntheticModel, TurnRequest, build_lane_executor,
    format_utc_iso8601, model_offer_diagnostics, provider_settings,
};
use ouro_mind::prompt::turn_context_of;
use ouro_mind::{Bundle, LaneName};
use ouro_providers::{
    FakeResponse, FakeTransport, HttpRequest, HttpResponse, HttpTransport, ProviderSettings,
    RecordingSleeper, TransportError,
};
use ouro_sense_host::identity::{BoundSender, GroupChat, Participant};
use ouro_sense_host::runner::{
    FrictionNote, ReplyTo, SILENT_REPLY, TurnReply, TurnRequest as SenseTurnRequest, TurnRunner,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
#[test]
fn ten_bundles_hear_with_one_model_and_a_private_model_stays_private() {
    use crate::turn_watchdog::{DEADLINE, stop_and_reap, wait_for_exit};
    use ouro_daemon::sense_bridge::voice_note_transcriber;
    use ouro_sense_host::transcribe::Transcriber;
    use sha2::{Digest, Sha256};
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    // Only the child sees this home. No test reads or writes the developer's models.
    const CHILD: &str = "voice-notes-in-a-fresh-home";
    const MODEL: &str = "tools/whisper-cpp/models/ggml-large-v3-turbo-q5_0.bin";
    if std::env::args_os().next().unwrap() != CHILD {
        let home = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg0(CHILD)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("HOME", home.path())
            .spawn()
            .unwrap();
        match wait_for_exit(&mut child, DEADLINE, None) {
            Ok(Some(status)) => assert!(status.success()),
            result => panic!("voice notes: {result:?}; {}", stop_and_reap(&mut child)),
        }
        assert_eq!(
            std::fs::read(home.path().join(".ouro-cli").join(MODEL)).unwrap(),
            b"shared"
        );
        return;
    }
    let home = std::env::home_dir().unwrap();
    write(&home, "source", "shared");
    write(&home, "audio", "fixture");
    for (name, body) in [("ffmpeg", "exit 0"), ("whisper-cli", r#"cat "$2""#)] {
        write(&home, name, &format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(home.join(name), PermissionsExt::from_mode(0o700)).unwrap();
    }
    let hear = |state: &Path, source: &str| {
        let mut ear = voice_note_transcriber(state);
        ear.tools.dirs = vec![home.clone()];
        ear.model.url = format!("file://{}", home.join(source).display());
        ear.model.sha256 = format!("{:x}", Sha256::digest(b"shared"));
        ear.set_up().unwrap();
        ear.transcribe(&home.join("audio")).unwrap()
    };
    let old = home.join("old.ouro/state");
    write(&old, MODEL, "private");
    assert_eq!(hear(&old, "offline"), "private");
    assert!(!home.join(".ouro-cli").join(MODEL).exists());
    for i in 1..=10 {
        let state = home.join(format!("{i}.ouro/state"));
        std::fs::create_dir_all(&state).unwrap();
        assert_eq!(
            hear(&state, if i == 1 { "source" } else { "offline" }),
            "shared"
        );
        assert!(!state.join(MODEL).exists());
    }
    assert_eq!(hear(&old, "offline"), "private");
    assert_eq!(std::fs::read(old.join(MODEL)).unwrap(), b"private");
    write(&home.join(".agentstate"), MODEL, "legacy");
    assert_eq!(hear(&home.join("another.ouro/state"), "offline"), "legacy");
}

#[test]
fn cached_or_keychain_only_credentials_are_not_counted_as_vault_copies() {
    let vault = Arc::new(MemoryVaultBackend::new());
    let keychain = Arc::new(MemoryKeychain::new());
    let manager = CredentialManager::new("backup-test", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_vault(vault.clone());
    keychain
        .set(
            "ouroboros-v2.backup-test",
            "providers/anthropic",
            "synthetic-keychain",
        )
        .unwrap();
    assert!(matches!(
        manager
            .resolve("anthropic", &CredentialLookup::default())
            .unwrap()
            .source,
        CredentialSource::Keychain
    ));
    assert!(!manager.provider_has_vault_copy("anthropic").unwrap());
    vault
        .set_secret("providers/anthropic", "apiKey", "synthetic-vault")
        .unwrap();
    assert!(manager.provider_has_vault_copy("anthropic").unwrap());
}

#[test]
fn a_lost_keychain_copy_comes_back_from_the_vault_and_is_put_back() {
    let payload = r#"{"githubToken":"gho_synthetic_recovered"}"#;
    let keychain = Arc::new(MemoryKeychain::new());
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let recovering = CredentialManager::new("reset-mac", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(Some(zeroize::Zeroizing::new(payload.into())))
        }));
    let found = recovering
        .resolve("github-copilot", &CredentialLookup::default())
        .unwrap();
    assert!(matches!(found.source, CredentialSource::Vault));
    assert_eq!(
        keychain
            .get("ouroboros-v2.reset-mac", "providers/github-copilot")
            .unwrap()
            .as_deref(),
        Some(payload)
    );

    // The next start finds it in the keychain and doesn't ask the vault.
    let restarted = CredentialManager::new("reset-mac", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(|_: &str| Err("the vault isn't asked".into())));
    let found = restarted
        .resolve("github-copilot", &CredentialLookup::default())
        .unwrap();
    assert!(matches!(found.source, CredentialSource::Keychain));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn both_copilot_names_share_one_reload() {
    let held = Arc::new(Mutex::new("gho_synthetic_old"));
    let read = held.clone();
    let manager = CredentialManager::new("reloader", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_provider_vault(Arc::new(move |_: &str| {
            let token = *read.lock().unwrap();
            Ok(Some(json!({"token": token}).to_string().into()))
        }));
    assert!(manager.provider_has_vault_copy("github-copilot").unwrap());
    *held.lock().unwrap() = "gho_synthetic_new";
    // Nothing is kept here yet, so this lookup can only have asked the vault again.
    manager.forget("copilot");
    let found = manager
        .resolve("copilot", &CredentialLookup::default())
        .unwrap();
    assert!(found.secret.contains("gho_synthetic_new"));
}

#[test]
fn this_machine_takes_the_vaults_copy_and_leaves_the_vault_alone() {
    let held = Arc::new(Mutex::new(Ok(Some("gho_synthetic_old"))));
    let read = held.clone();
    let keychain = Arc::new(MemoryKeychain::new());
    let manager = CredentialManager::new("taker", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(move |_: &str| {
            let answer: Result<Option<&str>, String> = read.lock().unwrap().clone();
            Ok(answer?.map(|token| json!({"token": token}).to_string().into()))
        }))
        .with_provider_vault_save(Arc::new(|_: &str, _: Option<&str>| {
            panic!("the vault is only read")
        }));
    let kept = || {
        let found = manager.resolve("github-copilot", &CredentialLookup::default());
        found.unwrap().secret.to_string()
    };
    assert!(kept().contains("gho_synthetic_old"));

    // Signed in again elsewhere: the copy here and the vault answer from a moment ago are old.
    *held.lock().unwrap() = Ok(Some("gho_synthetic_new"));
    assert!(kept().contains("gho_synthetic_old"));
    manager
        .store_from_provider_vault("github-copilot", false)
        .unwrap();
    assert!(kept().contains("gho_synthetic_new"));

    // Nothing to take leaves this machine's copy as it was.
    for nothing in [Ok(None), Err("the vault is locked".to_string())] {
        *held.lock().unwrap() = nothing;
        assert!(
            manager
                .store_from_provider_vault("github-copilot", false)
                .is_err()
        );
        assert!(kept().contains("gho_synthetic_new"));
    }

    // The vault's record has no place for an integration id, so this machine's stays.
    {
        manager
            .store(
                "github-copilot",
                r#"{"token":"gho_synthetic_new","integration_id":"mine"}"#,
            )
            .unwrap();
        *held.lock().unwrap() = Ok(Some("gho_synthetic_newest"));
        manager
            .store_from_provider_vault("github-copilot", false)
            .unwrap();
        assert!(kept().contains("gho_synthetic_newest"));
        assert!(kept().contains(r#""integration_id":"mine""#));
    }
}

/// A keychain that can't be written, as on a Linux host with no Secret Service.
struct ReadOnlyKeychain(Result<Option<&'static str>, &'static str>);

impl ouro_daemon::KeychainBackend for ReadOnlyKeychain {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        self.0.map(|held| held.map(Into::into)).map_err(Into::into)
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Err("no keychain here".into())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn backend_name(&self) -> &'static str {
        "test"
    }
}

#[test]
fn the_vaults_copy_is_used_where_the_keychain_cannot_be_written() {
    let manager = |keychain| {
        CredentialManager::new("no-keychain", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(ReadOnlyKeychain(keychain)))
            .with_provider_vault(Arc::new(|_: &str| {
                Ok(Some(
                    r#"{"token":"gho_synthetic_vault"}"#.to_string().into(),
                ))
            }))
    };
    assert!(matches!(
        manager(Ok(None)).store_from_provider_vault("github-copilot", false),
        Ok(CredentialSource::Vault)
    ));
    // The daemon, a process of its own, finds the same one.
    let found = manager(Ok(None)).resolve("github-copilot", &CredentialLookup::default());
    assert!(found.unwrap().secret.contains("gho_synthetic_vault"));
    // An older one would win over the vault, now or once a locked keychain opens, so this must not
    // answer that the new one is used.
    for older in [Ok(Some("gho_synthetic_old")), Err("the keychain is locked")] {
        assert!(
            manager(older)
                .store_from_provider_vault("github-copilot", false)
                .is_err()
        );
    }
}

/// A keychain that takes a write while it refuses reads, as when a person denies the read.
#[derive(Default)]
struct WriteOnlyKeychain(Mutex<Vec<String>>);

impl ouro_daemon::KeychainBackend for WriteOnlyKeychain {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        Err("the read was denied".into())
    }
    fn set(&self, _: &str, _: &str, secret: &str) -> Result<(), String> {
        self.0.lock().unwrap().push(secret.into());
        Ok(())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn backend_name(&self) -> &'static str {
        "test"
    }
}

#[test]
fn an_api_key_that_cannot_be_read_here_is_replaced_only_when_asked() {
    let keychain = Arc::new(WriteOnlyKeychain::default());
    let manager = CredentialManager::new("denied", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(|_: &str| {
            Ok(Some("sk-synthetic-vault".to_string().into()))
        }));
    let refused = manager
        .store_from_provider_vault("anthropic", false)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("the read was denied"), "{refused}");
    assert!(refused.contains("--replace"), "{refused}");
    assert!(keychain.0.lock().unwrap().is_empty());
    manager
        .store_from_provider_vault("anthropic", true)
        .unwrap();
    assert_eq!(*keychain.0.lock().unwrap(), ["sk-synthetic-vault"]);
}

/// A keychain whose credential is replaced, and the daemon told, while its first read is running.
#[derive(Default)]
struct ReplacedMidRead {
    manager: std::sync::OnceLock<std::sync::Weak<CredentialManager>>,
    reads: std::sync::atomic::AtomicUsize,
}

impl ouro_daemon::KeychainBackend for ReplacedMidRead {
    fn get(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        if self.reads.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(Some("sk-synthetic-new".into()));
        }
        let manager = self.manager.get().unwrap().upgrade().unwrap();
        manager.forget("anthropic");
        Ok(Some("sk-synthetic-old".into()))
    }
    fn set(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn backend_name(&self) -> &'static str {
        "test"
    }
}

#[test]
fn a_credential_replaced_while_it_is_being_read_is_read_again() {
    let keychain = Arc::new(ReplacedMidRead::default());
    let manager = Arc::new(
        CredentialManager::new("reader", Arc::new(SecretRedactor::new()))
            .with_keychain(keychain.clone()),
    );
    keychain.manager.set(Arc::downgrade(&manager)).unwrap();
    for _ in 0..2 {
        let found = manager.resolve("anthropic", &CredentialLookup::default());
        assert_eq!(found.unwrap().secret.as_str(), "sk-synthetic-new");
    }
}

#[test]
fn a_slow_vault_read_does_not_undo_a_credential_stored_meanwhile() {
    let keychain = Arc::new(MemoryKeychain::new());
    let stored = keychain.clone();
    let manager = CredentialManager::new("slow-vault", Arc::new(SecretRedactor::new()))
        .with_keychain(keychain.clone())
        .with_provider_vault(Arc::new(move |_: &str| {
            stored
                .set("ouroboros-v2.slow-vault", "providers/github-copilot", "new")
                .unwrap();
            Ok(Some("old".to_string().into()))
        }));
    let found = manager.resolve("github-copilot", &CredentialLookup::default());
    assert_eq!(found.unwrap().secret.as_str(), "new");
    assert_eq!(
        keychain
            .get("ouroboros-v2.slow-vault", "providers/github-copilot")
            .unwrap()
            .as_deref(),
        Some("new")
    );
}

#[test]
fn auth_saves_a_copilot_copy_in_the_vault_and_says_when_it_could_not() {
    let saved = Arc::new(Mutex::new(Vec::<String>::new()));
    let into = saved.clone();
    let manager = CredentialManager::new("auth-copy", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_provider_vault_save(Arc::new(move |_: &str, secret: Option<&str>| {
            into.lock().unwrap().extend(secret.map(String::from));
            Ok(())
        }));
    let given = r#" {"token":"gho_synthetic_given"} "#;
    assert!(matches!(
        manager.store("github-copilot", given).unwrap(),
        CredentialSource::Keychain
    ));
    assert_eq!(
        manager.save_to_provider_vault("github-copilot", given),
        Some(Ok(()))
    );
    assert_eq!(
        *saved.lock().unwrap(),
        [r#"{"token":"gho_synthetic_given"}"#]
    );
    assert_eq!(
        manager.save_to_provider_vault("unsupported", "synthetic"),
        None
    );

    let refused = CredentialManager::new("auth-copy", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_provider_vault_save(Arc::new(|_: &str, _: Option<&str>| {
            Err("vault locked".into())
        }));
    assert_eq!(
        refused.save_to_provider_vault("github-copilot", given),
        Some(Err("vault locked".into()))
    );

    // A connected vault already took it in `store`.
    let connected = CredentialManager::new("auth-copy", Arc::new(SecretRedactor::new()))
        .with_vault(Arc::new(MemoryVaultBackend::new()))
        .with_provider_vault_save(Arc::new(|_: &str, _: Option<&str>| Err("not asked".into())));
    assert_eq!(
        connected.save_to_provider_vault("github-copilot", given),
        None
    );
    assert_eq!(
        CredentialManager::new("auth-copy", Arc::new(SecretRedactor::new()))
            .save_to_provider_vault("github-copilot", given),
        None
    );
}

fn agent(extra: Value) -> Value {
    let mut base = json!({
        "name": "synthetic",
        "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "agentFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
    });
    for (k, v) in extra.as_object().unwrap() {
        base[k] = v.clone();
    }
    base
}

fn synthetic_bundle(dir: &Path, agent_json: &Value) -> PathBuf {
    let root = dir.join("synthetic.ouro");
    write(&root, "agent.json", &agent_json.to_string());
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Reply to a synthetic friend"})
            .to_string(),
    );
    write(
        &root,
        "arc/cares/care-1.json",
        &json!({"id": "care-1", "title": "Synthetic care", "status": "active"}).to_string(),
    );
    root
}

struct CountingModel(AtomicUsize);

impl ModelExecutor for CountingModel {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        SyntheticModel.complete(r, c)
    }
}

pub(crate) struct Danger(pub(crate) Arc<AtomicUsize>);

impl ToolExecutor for Danger {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true)
                .in_chat(),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        assert!(ctx.approved, "consequential tool ran without approval");
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("sent")
    }
}

#[test]
fn boots_inspects_and_reports_status_without_creating_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let inspect = d.inspect();
    assert_eq!(inspect["agent"], "synthetic");
    assert_eq!(inspect["lanes"]["outward"]["complete"], true);
    assert_eq!(inspect["senses"], json!(["cli"]));

    let status = d.status().unwrap();
    assert_eq!(status["ready"], true);
    assert_eq!(status["state"]["db_present"], false);
    // Nobody has messaged it, and a new release installs at a lull where launchd runs the job.
    assert_eq!(status.get("last_inbound_ms"), Some(&json!(null)));
    let on = if cfg!(target_os = "macos") {
        "on"
    } else {
        "unsupported"
    };
    assert_eq!(status["auto_update"], on);
    assert!(!root.join("state").exists());
    assert_eq!(d.doctor()["ok"], true);
}

#[test]
fn migrate_arc_imports_the_v1_layout_into_wal_sqlite_and_status_counts_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let receipt = d.migrate_arc().unwrap();
    assert_eq!(receipt.counts["obligations"], 1);
    assert_eq!(receipt.counts["cares"], 1);
    let again = d.migrate_arc().unwrap();
    assert!(
        again.inserted.values().all(|n| *n == 0),
        "import is idempotent"
    );

    let status = d.status().unwrap();
    assert_eq!(status["state"]["db_present"], true);
    assert_eq!(status["state"]["records"]["obligations"], 1);
    assert_eq!(status["state"]["records"]["cares"], 1);
}

#[test]
fn a_turn_runs_end_to_end_and_the_session_continues_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();
    d.migrate_arc().unwrap();

    let first = d
        .run_turn(&TurnRequest::new("s1", "hello there"), &SyntheticModel)
        .unwrap();
    assert_eq!(first.status, "completed");
    assert_eq!(first.text, "synthetic reply: hello there");
    assert!(first.events.contains(&"turn_end".to_string()));

    let model = CountingModel(AtomicUsize::new(0));
    let mut again = TurnRequest::new("s1", "and again");
    again.inbound_key = Some("cli:test:2".into());
    let second = d.run_turn(&again, &model).unwrap();
    assert_eq!(second.text, "synthetic reply: and again");

    let stored: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(root.join("state/sessions/s1.history.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stored.len(), 4, "two user and two assistant messages");

    let replay = d.run_turn(&again, &model).unwrap();
    assert_eq!(replay.status, "duplicate");
    assert_eq!(
        model.0.load(Ordering::SeqCst),
        1,
        "a replayed key never calls the model"
    );
    let got_ready = d.telemetry().into_iter();
    let got_ready = got_ready.filter(|event| event.name == "turn_preparation");
    assert_eq!(got_ready.count(), 2, "asking again gets no turn ready");
}

#[test]
fn a_tool_turn_writes_the_desk_record_through_the_loop() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let d = Daemon::open(&root).unwrap();

    let r = d
        .run_turn(
            &TurnRequest::new(
                "s2",
                r#"/tool desk_record_write {"text":"remember the milk"}"#,
            ),
            &SyntheticModel,
        )
        .unwrap();
    assert_eq!(r.status, "completed");
    assert_eq!(r.steps, 2);
    assert!(r.text.starts_with("synthetic: tool result: appended to"));
    let diary: Vec<_> = std::fs::read_dir(root.join("desk/_record/diary"))
        .unwrap()
        .collect();
    assert_eq!(diary.len(), 1);
    let text = std::fs::read_to_string(diary[0].as_ref().unwrap().path()).unwrap();
    assert!(text.contains("remember the milk"));
}

#[test]
fn a_consequential_tool_waits_for_a_digest_bound_approval_then_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let ran = Arc::new(AtomicUsize::new(0));
    let d = Daemon::open(&root)
        .unwrap()
        .with_tools(Box::new(Danger(ran.clone())));
    let req = TurnRequest::new("s3", r#"/tool wire_money {"amount":5}"#);

    let waiting = d.run_turn(&req, &SyntheticModel).unwrap();
    assert_eq!(waiting.status, "awaiting_approval");
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    let approval = waiting.approval.unwrap();

    let wrong = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: "0".repeat(64),
        approved: true,
        actor_trust: Trust::Family,
    };
    assert!(d.resume(&req, &wrong, &SyntheticModel).is_err());
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "a tampered digest runs nothing"
    );

    let right = ApprovalAnswer {
        digest: approval["digest"].as_str().unwrap().into(),
        ..wrong
    };
    assert!(d.resume(&req, &right, &Stopped).is_err());
    assert_eq!(ran.load(Ordering::SeqCst), 0, "a stopped turn runs nothing");

    let done = d.resume(&req, &right, &SyntheticModel).unwrap();
    assert_eq!(done.status, "completed", "and its approval is still open");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(
        d.resume(&req, &right, &SyntheticModel).is_err(),
        "single use"
    );
}

#[test]
fn mid_turn_clock_counts_the_approval_pause_in_the_askers_time() {
    check_approval_clock(false, false);
}

#[test]
fn mid_turn_clock_survives_a_cut_off_reply_before_approval() {
    check_approval_clock(true, false);
}

#[test]
fn mid_turn_clock_survives_overflow_between_approvals() {
    check_approval_clock(false, true);
}

fn check_approval_clock(cut_off: bool, overflow: bool) {
    use ouro_mind::testing::ScriptedModel;

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    write(
        &root,
        "friends/sam.json",
        r#"{"id":"sam","name":"Sam","kind":"human","trustLevel":"friend","externalIds":[]}"#,
    );
    write(
        &root,
        "friends/_rhythms/sam.json",
        r#"{"friendId":"sam","timeZone":"America/Los_Angeles","timeZoneBasis":"stated"}"#,
    );
    let clock = Arc::new(ManualClock::new(1_797_777_000_499));
    let ran = Arc::new(AtomicUsize::new(0));
    let open = || {
        Daemon::open(&root)
            .unwrap()
            .with_clock(clock.clone())
            .with_tools(Box::new(Danger(ran.clone())))
    };
    let mut req = TurnRequest::new("s3", "Check the invoice");
    req.friend_id = Some("sam".into());
    if overflow {
        // An overflow cuts only what came before the turn.
        let mut earlier = req.clone();
        earlier.message = "An older question".into();
        earlier.inbound_key = Some("earlier".into());
        open().run_turn(&earlier, &SyntheticModel).unwrap();
    }
    let propose = |id: &str| {
        Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use(
                id,
                "wire_money",
                json!({"amount":5}),
            )),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    };
    let elapsed = clock.clone();
    let model = ScriptedModel::new(Box::new(move |_, n| {
        if cut_off && n == 0 {
            return Ok(vec![
                ModelEvent::TextDelta("Checking the ".into()),
                ModelEvent::Stop(StopReason::MaxTokens),
            ]);
        }
        elapsed.advance(55 * 60_000);
        propose("a")
    }));
    let approve = |card: Value| ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let mut answer = approve(open().run_turn(&req, &model).unwrap().approval.unwrap());
    if overflow {
        let retry = ScriptedModel::new(Box::new(move |_, n| {
            if n == 0 {
                return Err(ModelError::ContextOverflow("prompt is too long".into()));
            }
            propose("b")
        }));
        let report = open()
            .decide_approval(&answer, None, LaneName::Outward, &retry)
            .unwrap();
        assert_eq!(report.overflow_retries, 1);
        let requests = retry.requests();
        assert_eq!(requests.len(), 2);
        let openings = |n: usize| {
            let messages = requests[n].messages.iter();
            messages.filter(|m| turn_context_of(m).is_some()).count()
        };
        assert_eq!((openings(0), openings(1)), (2, 1));
        answer = approve(report.approval.unwrap());
    }
    clock.advance(5 * 60_000 + 1);
    let resumed = CapturingSynthetic::new();
    open()
        .decide_approval(&answer, None, LaneName::Outward, resumed.as_ref())
        .unwrap();
    let requests = resumed.seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(ran.load(Ordering::SeqCst), if overflow { 2 } else { 1 });
    let step = requests[0].sendable().messages.last().unwrap().text();
    assert!(step.contains("time_utc: 2026-12-20T15:30:00Z"), "{step}");
    assert!(
        step.contains("local_time: Sun 20 Dec 7:30am, morning (America/Los_Angeles, Sam's time)"),
        "{step}"
    );
    assert_eq!(step.matches("local_time:").count(), 1);
}

fn answer_to(approval: &Value, approved: bool) -> ApprovalAnswer {
    ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved,
        actor_trust: Trust::Family,
    }
}

/// A guest reads what people said in the chat, but not the call it led to or that it waits.
fn assert_not_told_of_the_call(heard: &str) {
    for private in ["Waiting for approval", "called `wire_money`", "tool_use"] {
        assert!(!heard.contains(private), "{heard}");
    }
}

#[test]
fn an_approval_answered_after_another_message_still_settles_its_call_once() {
    for approved in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path(), &agent(json!({})));
        let ran = Arc::new(AtomicUsize::new(0));
        let d = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(Danger(ran.clone())));
        let mut req = TurnRequest::new("s3", r#"/tool wire_money {"amount":5}"#);
        req.trust = Trust::Family;
        let approval = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();

        let model = Heard(Mutex::new(String::new()));
        let mut meanwhile = TurnRequest::new("s3", "is it raining?");
        meanwhile.trust = Trust::Family;
        let reply = d.run_turn(&meanwhile, &model).unwrap();
        assert_eq!(reply.status, "completed");
        let heard = model.0.lock().unwrap().clone();
        assert!(
            heard.contains("Waiting for approval: the `wire_money` call"),
            "{heard}"
        );
        let mut guest = TurnRequest::new("s3", "anything new?");
        guest.trust = Trust::Acquaintance;
        d.run_turn(&guest, &model).unwrap();
        let heard = model.0.lock().unwrap().clone();
        assert_not_told_of_the_call(&heard);

        let answer = answer_to(&approval, approved);
        assert!(d.resume(&req, &answer, &Stopped).is_err());
        assert_eq!(ran.load(Ordering::SeqCst), 0, "a stopped turn runs nothing");
        let done = d.resume(&req, &answer, &model).unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(approved));
        let heard = model.0.lock().unwrap().clone();
        assert!(heard.contains("is it raining?"), "{heard}");
        assert!(d.resume(&req, &answer, &model).is_err(), "single use");
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(approved));

        // The moved step still belongs to the trust that asked for it.
        d.run_turn(&guest, &model).unwrap();
        let heard = model.0.lock().unwrap().clone();
        assert_not_told_of_the_call(&heard);
        d.run_turn(&meanwhile, &model).unwrap();
        let heard: Vec<Value> = serde_json::from_str(&model.0.lock().unwrap()).unwrap();
        let last = heard.last().unwrap().to_string();
        assert!(!last.contains("Waiting for approval"), "{last}");
    }
}

#[test]
fn two_calls_waiting_in_one_session_are_answered_in_either_order() {
    for order in [[0, 1], [1, 0]] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path(), &agent(json!({})));
        let ran = Arc::new(AtomicUsize::new(0));
        let d = Daemon::open(&root)
            .unwrap()
            .with_tools(Box::new(Danger(ran.clone())));
        let asks = [5, 7].map(|amount| {
            let text = format!(r#"/tool wire_money {{"amount":{amount}}}"#);
            let req = TurnRequest::new("s3", &text);
            let approval = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();
            (req, answer_to(&approval, true))
        });
        for (done, i) in order.into_iter().enumerate() {
            let (req, answer) = &asks[i];
            let model = Heard(Mutex::new(String::new()));
            let report = d.resume(req, answer, &model).unwrap();
            assert_eq!(report.status, "completed", "{order:?}");
            // It goes on knowing whether the other call still waits.
            let heard: Vec<Value> = serde_json::from_str(&model.0.lock().unwrap()).unwrap();
            let last = heard.last().unwrap().to_string();
            assert_eq!(last.contains("Waiting for approval"), done == 0, "{last}");
            let mut guest = TurnRequest::new("s3", "anything new?");
            guest.trust = Trust::Acquaintance;
            d.run_turn(&guest, &model).unwrap();
            let heard = model.0.lock().unwrap().clone();
            assert_not_told_of_the_call(&heard);
            assert_eq!(ran.load(Ordering::SeqCst), done + 1, "{order:?}");
        }
    }
}

/// The model of a turn stopped while it waited to start.
struct Stopped;

impl ModelExecutor for Stopped {
    fn stopped(&self) -> bool {
        true
    }
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        Err(ModelError::Cancelled)
    }
}

/// What an approved turn is asked when the conversation went on before the yes.
pub(crate) fn is_still_asked(req: &ModelRequest) -> bool {
    let last = req.messages.last().map(Message::text).unwrap_or_default();
    last.contains("RUN: ") && last.contains("STOP: ")
}

fn says(text: &str, stop: StopReason) -> Result<ModelStream, ModelError> {
    let events = vec![
        Ok(ModelEvent::TextDelta(text.into())),
        Ok(ModelEvent::Stop(stop)),
    ];
    Ok(Box::new(events.into_iter()))
}

/// Keeps the messages of the last request, and lets every approved call still go.
struct Heard(Mutex<String>);

impl ModelExecutor for Heard {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        *self.0.lock().unwrap() = serde_json::to_string(&req.messages).unwrap();
        if is_still_asked(req) {
            return says("RUN", StopReason::EndTurn);
        }
        SyntheticModel.complete(req, cancel)
    }
}

/// Answers whether an approved call still goes with `says`, and keeps every request.
struct Asked {
    says: &'static str,
    stop: StopReason,
    /// Somebody writes this in the chat while it is asked the first time.
    meanwhile: Mutex<Option<(CancelToken, &'static str)>>,
    /// Happens while it is asked the first time.
    then: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Whether the first question has more in it than the model takes.
    too_long: Mutex<bool>,
    questions: Mutex<Vec<String>>,
    last: Mutex<String>,
}

impl Asked {
    fn with(says: &'static str) -> Self {
        Self {
            says,
            stop: StopReason::EndTurn,
            meanwhile: Mutex::new(None),
            then: Mutex::new(None),
            too_long: Mutex::new(false),
            questions: Mutex::default(),
            last: Mutex::default(),
        }
    }
}

impl ModelExecutor for Asked {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let sent = serde_json::to_string(&req.messages).unwrap();
        if is_still_asked(req) {
            self.questions.lock().unwrap().push(sent);
            if std::mem::take(&mut *self.too_long.lock().unwrap()) {
                return Err(ModelError::ContextOverflow("too long".into()));
            }
            if let Some((chat, words)) = self.meanwhile.lock().unwrap().take() {
                chat.steer(words);
            }
            if let Some(then) = self.then.lock().unwrap().take() {
                then();
            }
            return match self.says {
                "" => Err(ModelError::Refused("policy".to_string().into())),
                "outage" => Err(ModelError::Unavailable("the line is down".into())),
                text => says(text, self.stop.clone()),
            };
        }
        *self.last.lock().unwrap() = sent;
        SyntheticModel.complete(req, cancel)
    }
}

/// An agent asked to wire 5, and then told something else in the same chat.
fn asked_to_wire(
    dir: &Path,
    since: Option<&str>,
) -> (Daemon, TurnRequest, ApprovalAnswer, Arc<AtomicUsize>) {
    let root = synthetic_bundle(
        dir,
        &agent(json!({"context": {"maxTokens": 20_000, "contextMargin": 20}})),
    );
    let ran = Arc::new(AtomicUsize::new(0));
    let d = Daemon::open(&root)
        .unwrap()
        .with_tools(Box::new(Danger(ran.clone())));
    let mut req = TurnRequest::new("s3", r#"/tool wire_money {"amount":5}"#);
    req.trust = Trust::Family;
    let approval = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();
    if let Some(since) = since {
        let mut since = TurnRequest::new("s3", since);
        since.trust = Trust::Family;
        d.run_turn(&since, &SyntheticModel).unwrap();
    }
    (d, req, answer_to(&approval, true), ran)
}

#[test]
fn an_approved_call_runs_after_other_talk_only_when_the_turn_says_exactly_that_it_still_goes() {
    for (says, runs) in [
        ("RUN", true),
        ("\nRUN\n", true),
        ("STOP", false),
        ("RUN.", false),
        ("run", false),
        ("RUN, they only changed the subject", false),
        // The model refuses the question.
        ("", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("only if it is under 4"));
        let model = Asked::with(says);
        let done = d.resume(&req, &yes, &model).unwrap();
        assert_eq!(done.status, "completed", "{says:?}");
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(runs), "{says:?}");
        let questions = model.questions.lock().unwrap();
        let [question] = &questions[..] else {
            panic!("asked {} times", questions.len());
        };
        for told in ["only if it is under 4", "wire_money", "amount"] {
            assert!(question.contains(told), "{question}");
        }
        // The turn goes on with what became of it, and isn't shown the question again.
        let last = model.last.lock().unwrap();
        assert!(!last.contains("STOP: "), "{last}");
        assert_eq!(last.contains("they approved it"), !runs, "{last}");
        assert!(!last.contains("denied"), "{last}");
        drop(last);
        assert!(d.resume(&req, &yes, &model).is_err(), "single use");
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(runs));
    }
}

#[test]
fn a_cut_off_answer_never_lets_an_approved_call_go() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("only if it is under 4"));
    let model = Asked {
        stop: StopReason::MaxTokens,
        ..Asked::with("RUN")
    };
    d.resume(&req, &yes, &model).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[test]
fn an_approved_call_runs_at_once_when_nothing_was_said_since() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
    let model = Asked::with("STOP");
    d.resume(&req, &yes, &model).unwrap();
    assert!(model.questions.lock().unwrap().is_empty());
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// The chat's history takes no note while a call waits there.
#[test]
fn what_another_session_told_the_chat_is_read_before_an_approved_call_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
    let recorder = d.outbound_recorder("steer_session");
    recorder.note("s3", "cli:helper", "1", "The shop has closed.", 1_000);
    assert!(d.resume(&req, &yes, &Asked::with("outage")).is_err());
    let model = Asked::with("STOP");
    d.resume(&req, &yes, &model).unwrap();
    let questions = model.questions.lock().unwrap();
    assert_eq!(questions.len(), 1);
    assert!(questions[0].contains("The shop has closed."));
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    let last = model.last.lock().unwrap();
    assert_eq!(last.matches("The shop has closed.").count(), 1, "{last}");
    drop(last);

    let next = Asked::with("");
    let mut later = TurnRequest::new("s3", "hello again");
    later.trust = Trust::Family;
    d.run_turn(&later, &next).unwrap();
    let last = next.last.lock().unwrap();
    assert_eq!(last.matches("The shop has closed.").count(), 1, "{last}");
}

#[test]
fn an_outage_while_it_is_asked_leaves_the_approval_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("nice weather"));
    assert!(d.resume(&req, &yes, &Asked::with("outage")).is_err());
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    d.resume(&req, &yes, &Asked::with("RUN")).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// Refuses, or fails on, whatever is said to it.
struct Cannot(bool);

impl ModelExecutor for Cannot {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        Err(match self.0 {
            true => ModelError::Refused("policy".to_string().into()),
            false => ModelError::InvalidRequest("HTTP 400".into()),
        })
    }
}

fn says_to(d: &Daemon, key: &str, words: &str, model: &dyn ModelExecutor) {
    let mut since = TurnRequest::new("s3", words);
    since.trust = Trust::Family;
    since.inbound_key = Some(key.into());
    let _ = d.run_turn(&since, model);
}

#[test]
fn an_approved_call_never_runs_past_words_that_a_model_refused() {
    for harmless_too in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
        says_to(&d, "terms", "only if it is under 4", &Cannot(true));
        if harmless_too {
            says_to(&d, "weather", "nice weather", &SyntheticModel);
        }
        let model = Asked::with("RUN");
        let done = d.resume(&req, &yes, &model).unwrap();
        assert_eq!((&*done.status, done.call_ran), ("completed", Some(false)));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert!(model.questions.lock().unwrap().is_empty(), "nothing to ask");
        let last = model.last.lock().unwrap();
        assert!(last.contains("isn't all in front of you"), "{last}");
        assert!(!last.contains("only if it is under 4"), "{last}");
        drop(last);
        assert!(d.resume(&req, &yes, &model).is_err(), "single use");
    }
}

#[test]
fn words_refused_before_the_request_hold_nothing_back() {
    let dir = tempfile::tempdir().unwrap();
    let (d, mut req, yes, ran) = asked_to_wire(dir.path(), None);
    let no = ApprovalAnswer {
        approved: false,
        ..yes
    };
    d.resume(&req, &no, &SyntheticModel).unwrap();
    says_to(&d, "terms", "something else", &Cannot(true));
    req.inbound_key = Some("again".into());
    let approval = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();
    says_to(&d, "weather", "nice weather", &SyntheticModel);
    d.resume(&req, &answer_to(&approval, true), &Asked::with("RUN"))
        .unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// Asks for the same call once more when it goes on, and then says that it's done. It lets every
/// call go.
struct AsksAgain {
    steps: AtomicUsize,
    takes_pictures: bool,
}

impl ModelExecutor for AsksAgain {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut blocks = req.messages.iter().flat_map(|m| &m.content);
        if !self.takes_pictures && blocks.any(|b| matches!(b, ContentBlock::Media { .. })) {
            return Err(ModelError::InvalidRequest("no pictures".into()));
        }
        if is_still_asked(req) {
            return says("RUN", StopReason::EndTurn);
        }
        if self.steps.fetch_add(1, Ordering::SeqCst) > 0 {
            return says("It's done.", StopReason::EndTurn);
        }
        let call = ContentBlock::tool_use("again", "wire_money", json!({"amount": 5}));
        let events = vec![
            Ok(ModelEvent::Block(call)),
            Ok(ModelEvent::Stop(StopReason::ToolUse)),
        ];
        Ok(Box::new(events.into_iter()))
    }
}

#[test]
fn a_yes_to_a_later_request_of_the_same_turn_counts_only_what_was_refused_since_that_one() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
    says_to(&d, "terms", "only if it is under 4", &Cannot(true));
    let model = AsksAgain {
        steps: AtomicUsize::new(0),
        takes_pictures: true,
    };
    let asked = d.resume(&req, &yes, &model).unwrap().approval.unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    d.resume(&req, &answer_to(&asked, true), &model).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

/// A call that opened a file doesn't say how much of it was read. What joined the turn before it
/// asked was part of what it asked about, and the next request comes after the file.
#[test]
fn a_file_sent_since_holds_one_yes_unless_all_of_it_is_in_front() {
    for (kind, joined, takes_pictures, runs) in [
        ("application/pdf", false, true, false),
        ("application/pdf", true, true, true),
        ("image/png", false, true, true),
        ("image/png", false, false, false),
    ] {
        let case = format!("{kind} {joined} {takes_pictures}");
        a_yes_after_a_file(kind, joined, takes_pictures, runs, &case);
    }
}

/// `joined` is whether the turn that asked had read it, before it was given back for a turn of its
/// own.
fn a_yes_after_a_file(kind: &str, joined: bool, takes_pictures: bool, runs: bool, case: &str) {
    const AT: u64 = 1_800_000_000_000;
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let ran = Arc::new(AtomicUsize::new(0));
    let clock = Arc::new(ManualClock::new(AT));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(clock.clone())
        .with_tools(Box::new(Danger(ran.clone())));
    let mut req = TurnRequest::new("imessage:room", r#"/tool wire_money {"amount":5}"#);
    req.trust = Trust::Family;
    req.transport = Some("imessage".into());
    let asked = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();
    clock.advance(1_000);
    let payload = json!({"sense_id": "imessage", "params": {"transport": "imessage",
        "conversation_id": "room", "sender_external_id": "robin@example.com",
        "idempotency_key": "terms", "sent_at": AT + 1_000,
        "content_blocks": [{"kind": "text", "text": "these terms"}],
        "attachments": [{"handle": "attachment:imessage:1", "mime": kind,
            "bytes": 3, "name": "terms"}], "transport_meta": {}}});
    let event = ouro_arc::InboundEvent {
        transport: "imessage",
        idempotency_key: "terms",
        payload: &payload,
    };
    let arc = d.arc_store().unwrap();
    let arrived = if joined { AT - 1_000 } else { AT + 1_000 };
    arc.record_inbound(&event, arrived).unwrap();
    arc.begin_turn("terms", 3, AT + 1_000).unwrap();
    arc.complete_turn("terms").unwrap();
    let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    let note = format!(
        "these terms\n[attachment attachment:imessage:1 \"terms\" {kind} 3 bytes at /kept/terms]"
    );
    let mut content = vec![json!({"type": "text", "text": note})];
    if kind == "image/png" {
        let picture = ContentBlock::media("data:image/png;base64,AA==", kind, Some("terms".into()));
        content.push(serde_json::to_value(picture).unwrap());
    }
    let read_first = json!({"role": "user", "content": &content});
    let own = [
        json!({"id": format!("{}terms", ouro_core::effort::TURN_MARK), "role": "user",
            "content": &content}),
        json!({"role": "assistant", "content": [{"type": "tool_use", "id": "opens",
            "name": "shell", "input": {"command": "head -1 /kept/terms"}}]}),
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "opens",
            "content": "continued on page 2", "is_error": false}]}),
    ];
    for said in joined.then_some(read_first).into_iter().chain(own) {
        let add = "UPDATE runtime_blobs SET body = json_insert(body, '$[#]', json(?1)) \
                   WHERE key LIKE '%:imessage:room'";
        assert_eq!(store.execute(add, [said.to_string()]).unwrap(), 1);
    }
    clock.advance(1_000);
    let model = AsksAgain {
        steps: AtomicUsize::new(0),
        takes_pictures,
    };
    let next = d.resume(&req, &answer_to(&asked, true), &model).unwrap();
    let first = usize::from(runs);
    assert_eq!(ran.load(Ordering::SeqCst), first, "{case}");
    let next = next.approval.unwrap();
    clock.advance(1_000);
    d.resume(&req, &answer_to(&next, true), &model).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), first + 1, "{case}");
}

/// A yes that is given on the machine itself doesn't pass through the chat's own turn.
#[test]
fn a_yes_given_elsewhere_never_runs_past_what_the_chat_could_not_read() {
    const AT: u64 = 1_800_000_000_000;
    for (became, chat, asked_about, runs) in [
        ("answered", "room", true, true),
        ("answered, then trimmed", "room", false, false),
        ("answered with a number", "room", false, true),
        ("answered another request", "room", false, true),
        ("answered by somebody else", "room", false, false),
        ("answered by somebody else's button", "room", false, false),
        ("answered", "other-room", false, true),
        ("answered in a thread", "room", true, true),
        ("refused", "room", false, false),
        ("refused", "other-room", false, true),
        ("read again", "room", true, true),
        ("refused by another copy", "room", false, false),
        ("failed", "room", true, true),
        ("failed with a file", "room", false, false),
        ("waiting", "room", true, true),
        ("failed news", "room", false, true),
        ("failed, then answered", "room", true, true),
        ("answered for its first words", "room", true, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic_bundle(dir.path(), &agent(json!({})));
        let ran = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(ManualClock::new(AT));
        let d = Daemon::open(&root)
            .unwrap()
            .with_clock(clock.clone())
            .with_tools(Box::new(Danger(ran.clone())));
        // Only here is a thread a session of its own.
        let sense = match became {
            "answered in a thread" => "teams",
            _ => "imessage",
        };
        let room = format!("{sense}:room");
        let mut req = TurnRequest::new(&room, r#"/tool wire_money {"amount":5}"#);
        req.trust = Trust::Family;
        req.transport = Some(sense.into());
        let arc = d.arc_store().unwrap();
        if became.starts_with("answered by somebody else") {
            let asks = json!({"sense_id": sense, "params": {"transport": sense,
                "conversation_id": "room", "sender_external_id": "sam@example.com"}});
            let event = ouro_arc::InboundEvent {
                transport: sense,
                idempotency_key: "asks",
                payload: &asks,
            };
            arc.record_inbound(&event, AT).unwrap();
            req.inbound_key = Some("asks".into());
        }
        let asked = d.run_turn(&req, &SyntheticModel).unwrap().approval.unwrap();
        clock.advance(1_000);
        let writes = |key: &str| {
            let words = match became {
                "answered with a number" => "no 1234",
                "answered another request" => "3000",
                "answered by somebody else" => "deny 3001",
                _ => "nice weather",
            };
            let files = match became {
                "failed with a file" => json!([{"handle": "attachment:imessage:1",
                    "mime": "image/png", "bytes": 3, "name": "terms.png"}]),
                _ => json!([]),
            };
            let thread = (became == "answered in a thread").then_some("t1");
            let meta = match became {
                "failed news" => json!({ouro_sense_host::relay::RELAY_META: {}}),
                _ => json!({}),
            };
            let block = match became {
                "answered by somebody else's button" => json!({"kind": "approval_answer",
                    "request_id": "r", "digest": "d", "decision": "denied"}),
                _ => json!({"kind": "text", "text": words}),
            };
            let payload = json!({"sense_id": sense, "params": {"transport": sense,
                "conversation_id": chat, "sender_external_id": "robin@example.com",
                "idempotency_key": key, "sent_at": AT + 1_000, "thread_id": thread,
                "content_blocks": [block], "attachments": files,
                "transport_meta": meta}});
            let event = ouro_arc::InboundEvent {
                transport: sense,
                idempotency_key: key,
                payload: &payload,
            };
            arc.record_inbound(&event, AT + 1_000).unwrap();
            arc.begin_turn(key, 3, AT + 1_000).unwrap();
        };
        writes("terms");
        match became {
            "waiting" => {}
            _ if became.starts_with("answered") && !became.ends_with("words") => {
                arc.complete_turn("terms").unwrap();
            }
            "refused by another copy" => {
                arc.complete_turn("terms").unwrap();
                let refusal = ouro_arc::Refusal {
                    key: "terms".into(),
                    chat: room.clone(),
                    ids: Vec::new(),
                    at_ms: AT + 1_000,
                };
                arc.learn_refusals(&[refusal]).unwrap();
            }
            "failed" | "failed with a file" | "failed news" => {
                arc.fail_turn("terms", "away", 0).unwrap();
            }
            "answered for its first words" => {
                arc.note_cut("terms", &["terms".into()], AT + 1_000)
                    .unwrap();
                arc.complete_turn("terms").unwrap();
                arc.settle_owed("terms", AT + 2_000).unwrap();
            }
            "failed, then answered" => {
                arc.fail_turn("terms", "away", 0).unwrap();
                arc.settle_owed("terms", AT + 2_000).unwrap();
            }
            _ => arc
                .refuse_turn(
                    "terms",
                    "policy",
                    None,
                    &[],
                    &Default::default(),
                    AT + 1_000,
                )
                .unwrap(),
        }
        if became == "answered another request" {
            arc.save_side_effect_payload("decisions:turn:terms", &json!({}))
                .unwrap();
        }
        if became == "read again" {
            writes("terms#alone");
            arc.complete_turn("terms#alone").unwrap();
        }
        // What the chat's own turn read of it, as it is kept.
        let opening = match became {
            "answered" if chat == "room" => Some(("terms", "nice weather")),
            "read again" => Some(("terms#alone", "nice weather")),
            "failed, then answered" => Some(("owed:1", "They wrote:\n  > nice weather")),
            _ => None,
        };
        if let Some((key, text)) = opening {
            let said = json!({"id": format!("{}{key}", ouro_core::effort::TURN_MARK),
                "role": "user", "content": [{"type": "text", "text": text}]});
            let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
            let add = "UPDATE runtime_blobs SET body = json_insert(body, '$[#]', json(?1)) \
                       WHERE key LIKE '%:imessage:room'";
            assert_eq!(store.execute(add, [said.to_string()]).unwrap(), 1);
        }
        let model = Asked::with("RUN");
        d.resume(&req, &answer_to(&asked, true), &model).unwrap();
        let case = format!("{became} in {chat}");
        let questions = model.questions.lock().unwrap();
        assert_eq!(questions.len(), usize::from(asked_about), "{case}");
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(runs), "{case}");
    }
}

#[test]
fn words_that_only_failed_are_shown_whole_before_an_approved_call_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
    let words = format!("{} only if it is under 4", "a long story ".repeat(60));
    says_to(&d, "terms", &words, &Cannot(false));
    let model = Asked::with("STOP");
    d.resume(&req, &yes, &model).unwrap();
    let questions = model.questions.lock().unwrap();
    assert_eq!(questions.len(), 1);
    assert!(questions[0].contains(&words), "{}", questions[0]);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

/// A long chat loses its oldest messages, and what was said since the request goes only after it.
#[test]
fn an_approved_call_never_runs_past_words_that_left_a_long_chat() {
    for (since, asked, runs) in [(1, 1, 1), (40, 0, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("only if it is under 4"));
        for n in 0..since {
            let talk = format!("{n} {}", "the harbour was lovely ".repeat(200));
            says_to(&d, &format!("talk-{n}"), &talk, &SyntheticModel);
        }
        let store = d.arc_store().unwrap();
        let kept = store.session_history_blob("s3").unwrap().unwrap();
        assert_eq!(kept.contains("under 4"), runs == 1, "{since}");
        let model = Asked::with("RUN");
        let done = d.resume(&req, &yes, &model).unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(model.questions.lock().unwrap().len(), asked, "{since}");
        assert_eq!(ran.load(Ordering::SeqCst), runs, "{since}");
        if runs == 0 {
            let last = model.last.lock().unwrap();
            assert!(last.contains("isn't all in front of you"), "{last}");
        }
    }
}

/// The driver's case: the request and the limit left, and a short exchange came after them.
#[test]
fn an_approved_call_never_runs_on_a_short_exchange_after_words_that_left() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("only if it is under 4"));
    for n in 0..40 {
        let talk = format!("{n} {}", "the harbour was lovely ".repeat(200));
        says_to(&d, &format!("talk-{n}"), &talk, &SyntheticModel);
    }
    says_to(&d, "short", "how was lunch?", &SyntheticModel);
    d.resume(&req, &yes, &Asked::with("RUN")).unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

/// The question itself can be too long for the model, which then is sent less of the chat. Only the
/// start of the turn that asked would keep the rest, and here that left before.
#[test]
fn an_approved_call_never_runs_past_words_that_left_as_it_was_asked() {
    for too_long in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (d, req, yes, ran) = asked_to_wire(dir.path(), Some("only if it is under 4"));
        let talk = "the harbour was lovely ".repeat(200);
        says_to(&d, "talk", &talk, &SyntheticModel);
        let store = rusqlite::Connection::open(ouro_arc::bundle_db_path(
            &dir.path().join("synthetic.ouro"),
        ));
        let cut = "UPDATE runtime_blobs SET body = json_remove(body, '$[0]') \
                   WHERE key LIKE '%:s3' AND json_extract(body, '$[1].role') = 'assistant'";
        assert_eq!(store.unwrap().execute(cut, []).unwrap(), 1);
        let model = Asked::with("RUN");
        *model.too_long.lock().unwrap() = too_long;
        d.resume(&req, &yes, &model).unwrap();
        let questions = model.questions.lock().unwrap();
        assert_eq!(questions.last().unwrap().contains("under 4"), !too_long);
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(!too_long));
    }
}

/// Writes `words` in the chat of [`asked_to_wire`], whose turn hasn't started.
fn waits_in(store: &ouro_arc::ArcStore, key: &str, words: &str) {
    let mut since = TurnRequest::new("s3", words);
    since.inbound_key = Some(key.into());
    let event = ouro_arc::InboundEvent {
        transport: "cli",
        idempotency_key: key,
        payload: &serde_json::to_value(&since).unwrap(),
    };
    let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
    store.record_inbound(&event, now).unwrap();
}

/// The yes and the words can both wait for the chat, and the yes can get it first.
#[test]
fn words_whose_turn_still_waits_are_shown_before_an_approved_call_goes() {
    for while_asked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let first = while_asked.then_some("how was lunch?");
        let (d, req, yes, ran) = asked_to_wire(dir.path(), first);
        let model = Asked::with("RUN");
        let store = d.arc_store().unwrap();
        let write = move || waits_in(&store, "terms", "only if it is under 4");
        if while_asked {
            *model.then.lock().unwrap() = Some(Box::new(write));
        } else {
            write();
        }
        d.resume(&req, &yes, &model).unwrap();
        let questions = model.questions.lock().unwrap();
        assert_eq!(questions.len(), 1 + usize::from(while_asked));
        let last = questions.last().unwrap();
        assert_eq!(last.matches("under 4").count(), 1, "{last}");
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn what_is_said_while_it_is_asked_is_read_before_an_approved_call_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, yes, ran) = asked_to_wire(dir.path(), None);
    let chat = CancelToken::new();
    chat.steer("how was lunch?");
    let model = Asked::with("RUN");
    *model.meanwhile.lock().unwrap() = Some((chat.clone(), "only if it is under 4"));
    d.resume_with_cancel(&req, &yes, &model, chat).unwrap();
    let questions = model.questions.lock().unwrap();
    let [first, second] = &questions[..] else {
        panic!("asked {} times", questions.len());
    };
    assert!(
        first.contains("lunch") && !first.contains("under 4"),
        "{first}"
    );
    assert!(
        second.contains("lunch") && second.contains("under 4"),
        "{second}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    // The turn itself still hears both.
    let last = model.last.lock().unwrap();
    assert!(last.contains("lunch") && last.contains("under 4"), "{last}");
}

#[test]
fn a_no_after_other_talk_is_never_asked_about() {
    let dir = tempfile::tempdir().unwrap();
    let (d, req, mut answer, ran) = asked_to_wire(dir.path(), Some("leave it"));
    answer.approved = false;
    let model = Asked::with("RUN");
    d.resume(&req, &answer, &model).unwrap();
    assert!(model.questions.lock().unwrap().is_empty());
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[test]
fn a_habit_written_after_approval_keeps_the_asker_not_the_approver() {
    check_habit_after_approval("fixture-chat", false, "fixture-asker");
}

#[test]
fn a_habit_written_after_approval_in_a_run_of_your_own_is_yours() {
    check_habit_after_approval("habit:nightly", false, r#"{"kind":"self"}"#);
}

#[test]
fn a_habit_written_after_approval_in_a_chat_names_the_asker() {
    check_habit_after_approval("fixture-chat", true, "Robin (friend_id: fixture-asker)");
}

fn check_habit_after_approval(session: &str, chat: bool, by: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root)
        .unwrap()
        .with_clock(clock.clone())
        .with_extra_tools(Arc::new(Danger(Arc::new(AtomicUsize::new(0)))));
    let own_run = session.starts_with("habit:");
    let mut ask = TurnRequest::new(session, "/tool wire_money {}");
    ask.trust = Trust::Family;
    if !own_run {
        ask.friend_id = Some("fixture-asker".into());
    }
    let asked = if own_run {
        // As with `run_habit_now`, the journal has no row for it.
        daemon.run_turn_unjournaled(&ask, &SyntheticModel, CancelToken::new())
    } else if chat {
        // A sense's journal row has the sender's address, not their name.
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::write(
            root.join("friends/fixture-asker.json"),
            r#"{"id":"fixture-asker","name":"Robin","trustLevel":"family","externalIds":[{"provider":"imessage","externalId":"robin@example.com"}]}"#,
        )
        .unwrap();
        let event = ouro_arc::InboundEvent {
            transport: "imessage",
            idempotency_key: "imessage:ask",
            payload: &json!({"params":{"transport":"imessage","conversation_id":"fixture-room","sender_external_id":"robin@example.com"}}),
        };
        let arc = daemon.arc_store().unwrap();
        arc.record_inbound(&event, 1_800_000_000_000).unwrap();
        ask.transport = Some("imessage".into());
        ask.inbound_key = Some("imessage:ask".into());
        daemon.run_turn_unjournaled(&ask, &SyntheticModel, CancelToken::new())
    } else {
        daemon.run_turn(&ask, &SyntheticModel)
    };
    let approval = asked.unwrap().approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: false,
        actor_trust: Trust::Family,
    };
    clock.advance(30_000);
    let mut resumed = TurnRequest::new(session, "");
    resumed.trust = Trust::Family;
    resumed.friend_id = Some("fixture-approver".into());
    let model = ouro_mind::testing::ScriptedModel::new(Box::new(|_, step| {
        if step == 0 {
            let input =
                json!({"path":"habits/report.md","content":"---\ncadence: 1h\n---\nReview."});
            return Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use("create", "write_file", input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        Ok(vec![
            ModelEvent::TextDelta("Ready.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    daemon.resume(&resumed, &answer, &model).unwrap();
    let file = std::fs::read_to_string(root.join("habits/report.md")).unwrap();
    assert!(
        file.contains(by) && (own_run || file.contains("1800000000000")),
        "{file}"
    );
    assert!(!file.contains("fixture-approver"));
}

#[test]
fn a_chats_turn_holds_no_work_after_an_approval_either() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let ran = Arc::new(AtomicUsize::new(0));
    let daemon = Daemon::open(&root)
        .unwrap()
        .with_extra_tools(Arc::new(Danger(ran.clone())));
    for (n, (sense, trust)) in [
        ("imessage", Trust::Family),
        ("mail", Trust::Family),
        ("imessage", Trust::Friend),
        ("imessage", Trust::Own),
    ]
    .into_iter()
    .enumerate()
    {
        let session = format!("{sense}:fixture-room-{n}");
        let mut ask = TurnRequest::new(&session, "/tool wire_money {}");
        ask.trust = trust;
        ask.transport = Some(sense.into());
        let asked = daemon.run_turn(&ask, &SyntheticModel).unwrap();
        let approval = asked.approval.unwrap();
        let answer = ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        // The yes comes from a terminal.
        let mut yes = TurnRequest::new(&session, "");
        yes.trust = Trust::Family;
        let model = ouro_mind::testing::ScriptedModel::new(Box::new(|_, step| {
            if step == 0 {
                let query = json!({"names":["wire_money","write_file","arc_query","desk_search"]});
                return Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use("search", "find_tools", query)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]);
            }
            Ok(vec![
                ModelEvent::TextDelta("Ready.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        }));
        daemon.resume(&yes, &answer, &model).unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), n + 1);
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let has = |name: &str| request.tools.iter().any(|t| t.name == name);
            assert!(has("wire_money") && has("read_file"), "{sense}");
            for work in ["shell", "write_file"] {
                assert_eq!(has(work), sense == "mail", "{sense}: {work}");
            }
            let find = request
                .tools
                .iter()
                .find(|t| t.name == "find_tools")
                .unwrap();
            assert!(find.description.contains("wire_money"));
            assert_eq!(find.description.contains("write_file"), sense == "mail");
            for name in ["arc_query", "desk_search"] {
                assert_eq!(has(name), trust >= Trust::Own);
                assert_eq!(find.description.contains(name), trust >= Trust::Own);
            }
        }
        let ContentBlock::ToolResult {
            content,
            is_error: false,
            media,
            ..
        } = &requests[1].messages.last().unwrap().content[0]
        else {
            panic!("expected a successful search after approval in {sense}");
        };
        for (name, allowed) in [
            ("wire_money", true),
            ("write_file", sense == "mail"),
            ("arc_query", trust >= Trust::Own),
            ("desk_search", trust >= Trust::Own),
        ] {
            let found = content.contains(&format!("\"name\":\"{name}\""));
            assert_eq!(found, allowed, "{sense}: {content}");
            assert_eq!(
                media.iter().any(
                    |b| matches!(b, ContentBlock::ToolReference {tool_name} if tool_name == name)
                ),
                allowed
            );
        }
    }
}

#[test]
fn guidance_left_during_an_approval_reaches_the_turn_it_resumes_once() {
    check_approval_guidance(Trust::Friend);
    check_approval_guidance(Trust::Family);
}

fn check_approval_guidance(requester: Trust) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let ran = Arc::new(AtomicUsize::new(0));
    let d = Daemon::open(&root)
        .unwrap()
        .with_tools(Box::new(Danger(ran.clone())));
    let mut req = TurnRequest::new("s3", r#"/tool wire_money {"amount":5}"#);
    req.trust = requester;
    let waiting = d.run_turn(&req, &SyntheticModel).unwrap();
    let approval = waiting.approval.unwrap();

    let mut other = TurnRequest::new(
        "cli",
        r#"/tool steer_session {"session":"s3","guidance":"the invoice was already paid"}"#,
    );
    other.trust = Trust::Family;
    // `Danger` is all the first daemon offers; this one has the session tools.
    let steered = Daemon::open(&root)
        .unwrap()
        .run_turn(&other, &SyntheticModel)
        .unwrap();
    assert!(
        steered.text.contains("when it next runs"),
        "{}",
        steered.text
    );

    let answer = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    // What another chat was sent meanwhile. A Family member approves, but whoever asked reads on.
    let arc = d.arc_store().unwrap();
    let now = d.clock().now_ms();
    let attempt = ouro_arc::SideEffectAttempt {
        idempotency_key: "notice:1",
        action: "sense.outbound",
        digest: "d",
        supports_idempotency: true,
        can_reconcile: false,
    };
    let text = format!("private {} the end", "x".repeat(300));
    let sent = json!({"transport": "imessage", "conversation_id": "c", "text": text});
    arc.begin_side_effect_with_payload(&attempt, &sent, None, now)
        .unwrap();
    arc.record_receipt("notice:1", &json!({}), now).unwrap();

    let model = Heard(Mutex::new(String::new()));
    let mut resumed = req.clone();
    resumed.trust = Trust::Family;
    d.resume(&resumed, &answer, &model).unwrap();
    let heard = model.0.lock().unwrap().clone();
    assert!(heard.contains(&format!("trust: {requester:?}")), "{heard}");
    assert_eq!(
        heard.matches("local_time:").count(),
        2,
        "opening and one reading with the waiting news: {heard}"
    );
    if requester == Trust::Family {
        assert!(
            heard.contains("private xxx") && !heard.contains("the end"),
            "{heard}"
        );
    } else {
        assert!(
            !heard.contains("private xxx") && !heard.contains("the end"),
            "{heard}"
        );
    }
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the approved call still runs"
    );
    let mut next = TurnRequest::new("s3", "and now?");
    next.trust = requester;
    d.run_turn(&next, &model).unwrap();
    let heard = model.0.lock().unwrap();
    let tail = heard.find("tool_result").unwrap();
    let paid: Vec<_> = heard
        .match_indices("the invoice was already paid")
        .collect();
    assert!(paid.len() == 1 && paid[0].0 < tail, "{heard}");
}

#[test]
fn long_sessions_drop_their_oldest_turns_and_keep_the_newest_word_for_word() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({"context": {"maxTokens": 6000, "contextMargin": 20}})),
    );
    let d = Daemon::open(&root).unwrap();
    let filler = "x".repeat(2400);
    let mut trimmed = 0;
    for i in 0..12 {
        let mut req = TurnRequest::new("long", &format!("turn {i} {filler}"));
        req.inbound_key = Some(format!("cli:long:{i}"));
        let r = d.run_turn(&req, &SyntheticModel).unwrap();
        trimmed += r.trimmed_messages;
    }
    assert!(trimmed > 0, "the session should have passed its limit");
    let stored: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(root.join("state/sessions/long.history.json")).unwrap(),
    )
    .unwrap();
    assert!(!stored.is_empty() && stored.len() < 24, "{}", stored.len());
    let text = |m: &Value| m.to_string();
    assert!(stored.iter().any(|m| text(m).contains("turn 11 ")));
    assert!(!stored.iter().any(|m| text(m).contains("turn 0 ")));
    assert!(
        !stored
            .iter()
            .any(|m| text(m).contains("compaction_summary"))
    );
}

#[test]
fn an_incomplete_lane_or_a_blocking_diagnostic_refuses_before_any_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({"agentFacing": {"provider": "synthetic"}})),
    );
    let d = Daemon::open(&root).unwrap();
    let mut req = TurnRequest::new("s", "hi");
    req.lane = ouro_mind::LaneName::Inner;
    let err = d.run_turn(&req, &SyntheticModel).unwrap_err();
    assert_eq!(err.code(), "bundle_not_ready");
    let DaemonError::BundleNotReady(found) = err else {
        panic!("expected diagnostics");
    };
    assert!(
        found.iter().any(|d| d.code == "provider_model_missing"),
        "{found:?}"
    );

    let other = tempfile::tempdir().unwrap();
    let secret = format!("sk-{}", "a".repeat(30));
    let root = synthetic_bundle(
        other.path(),
        &agent(json!({"integrations": {"openai": {"apiKey": secret}}})),
    );
    let d = Daemon::open(&root).unwrap();
    let err = d
        .run_turn(&TurnRequest::new("s", "hi"), &SyntheticModel)
        .unwrap_err();
    assert!(matches!(err, DaemonError::BundleNotReady(_)));
    assert!(!err.to_string().contains(&secret));
    assert_eq!(d.doctor()["ok"], false);
}

#[test]
fn provider_names_map_to_adapters_and_unknown_names_are_refused() {
    for name in [
        "anthropic",
        "openai",
        "openai-codex",
        "minimax",
        "github-copilot",
    ] {
        assert!(provider_settings(name, "test-credential").is_ok(), "{name}");
    }
    let err = provider_settings("nope", "x").unwrap_err();
    assert_eq!(err.code(), "provider_unsupported");
}

#[test]
fn github_copilot_json_credential_uses_direct_ghe_bearer_and_redacts_inner_token() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "github-copilot", "model": "gemini-4-neon"},
            "inner": {"provider": "github-copilot", "model": "gemini-4-neon"},
        })),
    );
    let bundle = Bundle::load(&root).unwrap();

    // 1. JSON credential with non-HTTPS non-loopback base_url is rejected fail-closed.
    let bad_payload = json!({
        "token": "opaque-secret-token-never-leak-777",
        "base_url": "http://copilot-api.example.ghe.com"
    })
    .to_string();
    let err = provider_settings("github-copilot", &bad_payload).unwrap_err();
    assert_eq!(err.code(), "credential_error");
    assert!(
        !err.to_string()
            .contains("opaque-secret-token-never-leak-777")
    );

    // 2. CredentialManager::store also rejects non-HTTPS non-loopback base_url and redacts inner tokens.
    let redactor = Arc::new(SecretRedactor::new());
    let keychain = Arc::new(MemoryKeychain::new());
    let creds = CredentialManager::new("ghe-agent", Arc::clone(&redactor))
        .with_keychain(Arc::clone(&keychain) as Arc<dyn ouro_daemon::KeychainBackend>);
    assert!(matches!(
        creds.store("github-copilot", &bad_payload),
        Err(CredentialError::Invalid { .. })
    ));

    let ghe_token = "gho_ghe_direct_bearer_token_9876543210";
    let ghe_payload = json!({
        "token": ghe_token,
        "base_url": "https://copilot-api.example.ghe.com"
    })
    .to_string();
    assert_eq!(
        creds.store("github-copilot", &ghe_payload).unwrap(),
        CredentialSource::Keychain
    );

    // Also verify opaque (non-gho_) inner tokens in JSON payloads are registered with SecretRedactor.
    let opaque_inner = "opaque-copilot-inner-secret-xyz987";
    let opaque_payload = json!({
        "githubToken": opaque_inner,
        "baseUrl": "https://copilot-api.example.ghe.com"
    })
    .to_string();
    let redactor2 = Arc::new(SecretRedactor::new());
    let creds2 = CredentialManager::new("ghe-agent-2", Arc::clone(&redactor2))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    let resolved = creds2
        .resolve(
            "github-copilot",
            &CredentialLookup {
                inline: Some((opaque_payload.clone(), CredentialSource::Stdin)),
                ..CredentialLookup::default()
            },
        )
        .unwrap();
    assert_eq!(resolved.source, CredentialSource::Stdin);
    assert!(
        !redactor2
            .redact(&format!("error mentioning {opaque_inner}"))
            .contains(opaque_inner),
        "inner token from JSON credential must be redacted on its own"
    );
    assert!(
        !redactor2
            .redact(&format!("raw {opaque_payload}"))
            .contains(opaque_inner),
        "raw JSON credential must also be redacted"
    );

    // 3. provider_settings returns direct CopilotConfig with copilot-developer-cli.
    let settings = provider_settings("github-copilot", &ghe_payload).unwrap();
    let ProviderSettings::Copilot(cfg) = settings else {
        panic!("expected ProviderSettings::Copilot");
    };
    assert_eq!(cfg.base_url, "https://copilot-api.example.ghe.com");
    assert_eq!(cfg.integration_id, "copilot-developer-cli");
    assert_eq!(cfg.credential_token(), ghe_token);

    // 4. A new copy with only the vault can run both provider calls against the saved endpoint.
    let vault_creds = CredentialManager::new("fresh-copy", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_provider_vault(Arc::new(move |_: &str| {
            Ok(Some(zeroize::Zeroizing::new(ghe_payload.clone())))
        }));
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data":[{
                "id":"gemini-4-neon",
                "capabilities":{"limits":{"max_context_window_tokens":1048576,"max_output_tokens":65536},
                "supports":{"tool_calls":true,"vision":true,"reasoning_effort":["low","medium","high"]}},
                "supported_endpoints":["/chat/completions"]
            }]}),
        ),
    );
    transport.route(
        "/chat/completions",
        FakeResponse::sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello ghe\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ),
    );
    let exec = build_lane_executor(
        &bundle.agent,
        LaneName::Outward,
        &Arc::new(vault_creds),
        &CredentialLookup::default(),
        transport.clone(),
        Arc::new(ManualClock::new(1_000)),
        Arc::new(MemorySink::default()),
    )
    .unwrap();
    let req = ModelRequest::new("outward", "gemini-4-neon", vec![Message::user_text("ping")]);
    let mut text = String::new();
    for ev in exec.complete(&req, &CancelToken::new()).unwrap() {
        if let ModelEvent::TextDelta(chunk) = ev.unwrap() {
            text.push_str(&chunk);
        }
    }
    assert_eq!(text, "hello ghe");

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs.iter()
            .all(|r| !r.url.contains("copilot_internal/v2/token"))
    );
    assert_eq!(reqs[0].url, "https://copilot-api.example.ghe.com/models");
    assert_eq!(
        reqs[0].header("authorization"),
        Some("Bearer gho_ghe_direct_bearer_token_9876543210")
    );
    assert_eq!(
        reqs[0].header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
    assert_eq!(
        reqs[1].url,
        "https://copilot-api.example.ghe.com/chat/completions"
    );
    assert_eq!(
        reqs[1].header("authorization"),
        Some("Bearer gho_ghe_direct_bearer_token_9876543210")
    );
    assert_eq!(
        reqs[1].header("copilot-integration-id"),
        Some("copilot-developer-cli")
    );
}

#[test]
fn hooks_json_in_the_bundle_blocks_a_tool_before_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    write(
        &root,
        "hooks.json",
        &json!({"hooks": [{"event": "preToolUse", "matcher": "desk_record_write",
            "action": {"decision": "block", "reason": "desk is frozen"}}]})
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let r = d
        .run_turn(
            &TurnRequest::new("h", r#"/tool desk_record_write {"text":"nope"}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert!(
        r.text.contains("desk is frozen") || r.text.contains("blocked"),
        "{}",
        r.text
    );
    assert!(!root.join("desk/_record/diary").exists());
}

struct CapturingSynthetic {
    seen: Mutex<Vec<ModelRequest>>,
}

impl CapturingSynthetic {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl ModelExecutor for CapturingSynthetic {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(r.clone());
        SyntheticModel.complete(r, c)
    }
}

/// The harness's evidence for the request's current turn: the `<turn_context>` block opening
/// the latest user message that carries one. It must carry no cache mark of its own.
fn turn_context(req: &ModelRequest) -> &str {
    let current = req
        .messages
        .iter()
        .rev()
        .find(|m| turn_context_of(m).is_some())
        .expect("the current user turn carries its turn context");
    assert!(
        matches!(
            current.content[0],
            ContentBlock::Text {
                cache_control: None,
                ..
            }
        ),
        "the current turn's evidence carries no cache mark"
    );
    turn_context_of(current).unwrap()
}

#[test]
fn utc_iso8601_formatter_handles_epoch_leap_day_and_modern_timestamps() {
    assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
    assert_eq!(
        format_utc_iso8601(1_709_210_096_000),
        "2024-02-29T12:34:56Z"
    );
    assert_eq!(
        format_utc_iso8601(1_767_225_600_000),
        "2026-01-01T00:00:00Z"
    );
}

#[test]
fn turn_preserves_cache_breakpoints_populates_volatile_context_and_propagates_lane_options() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {
                "provider": "synthetic",
                "model": "gemini-4-neon",
                "maxTokens": 32768,
                "effort": "high",
                "thinking": "adaptive"
            },
            "inner": {"provider": "synthetic", "model": "gemini-4-neon"}
        })),
    );
    let clock = Arc::new(ManualClock::new(1_767_225_600_000)); // 2026-01-01T00:00:00Z
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>);
    let model = CapturingSynthetic::new();

    let mut req1 = TurnRequest::new("cache-s1", "hello");
    req1.inbound_key = Some("k1".into());
    req1.trust = Trust::Family;
    req1.transport = Some("teams".into());
    req1.sender_name = Some("Ari".into());
    req1.friend_id = Some("friend-ari".into());
    d.run_turn_arc(&req1, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();

    clock.advance(60_000); // +1 minute
    let mut req2 = TurnRequest::new("cache-s1", "second turn");
    req2.inbound_key = Some("k2".into());
    req2.trust = Trust::Family;
    req2.transport = Some("teams".into());
    req2.sender_name = Some("Ari".into());
    req2.friend_id = Some("friend-ari".into());
    d.run_turn_arc(&req2, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);

    // Per-lane maxTokens, effort, and thinking propagate cleanly.
    assert_eq!(seen[0].max_tokens, Some(32_768));
    assert_eq!(seen[0].effort, Some(Effort::High));
    assert_eq!(
        seen[0].thinking,
        Some(ThinkingConfig {
            adaptive: true,
            budget_tokens: None,
        })
    );

    // Breakpoint 1: the one system block is cached and byte-identical even after the clock
    // advances.
    assert_eq!(seen[0].system.len(), 1);
    assert!(seen[0].system[0].cache_control.is_some());
    assert_eq!(seen[0].system, seen[1].system);

    // Volatile context rides on the current user turn and includes UTC time, sense, sender, and
    // trust.
    let (first, second) = (turn_context(&seen[0]), turn_context(&seen[1]));
    assert!(first.contains("time_utc: 2026-01-01T00:00:00Z"), "{first}");
    assert!(
        second.contains("time_utc: 2026-01-01T00:01:00Z"),
        "{second}"
    );
    assert!(first.contains("sense: teams"), "{first}");
    assert!(
        first.contains("sender: Ari (friend_id: friend-ari)"),
        "{first}"
    );
    assert!(first.contains("trust: Family"), "{first}");

    // Breakpoint 2: tool descriptors are deterministically sorted.
    let tool_names: Vec<_> = seen[0]
        .tools
        .iter()
        .map(|t| (t.defer_loading, t.name.as_str()))
        .collect();
    let mut sorted = tool_names.clone();
    sorted.sort();
    assert_eq!(tool_names, sorted);

    // Breakpoint 3: turn 2 marks the last stable message (assistant reply from turn 1)
    // without mutating persisted history.json!
    assert!(matches!(
        &seen[1].messages[1].content[0],
        ContentBlock::Text {
            cache_control: Some(cc),
            ..
        } if cc.kind == "ephemeral"
    ));
    let stored: Vec<Message> = serde_json::from_str(
        &std::fs::read_to_string(root.join("state/sessions/cache-s1.history.json")).unwrap(),
    )
    .unwrap();
    for msg in &stored {
        for block in &msg.content {
            if let ContentBlock::Text { cache_control, .. } = block {
                assert!(cache_control.is_none(), "stored history must stay clean");
            }
        }
    }
}

#[test]
fn sense_bridge_forwards_transport_sender_name_and_friend_id_into_volatile_context() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let clock = Arc::new(ManualClock::new(1_767_225_600_000));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>),
    );
    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );

    let sense_req = SenseTurnRequest {
        session_id: "teams:conv-42".into(),
        text: "ping from teams".into(),
        sender: BoundSender {
            transport: "teams".into(),
            external_id: "aad-user-1".into(),
            friend_id: Some("friend-alex".into()),
            display_name: Some("Alex".into()),
            friend_trust: Trust::Family,
            ceiling: Trust::Family,
            effective: Trust::Family,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: None,
        clean_context: false,
        answers: Vec::new(),
        askers: Vec::new(),
        inbound_key: None,
    };
    let reply = runner.run(&sense_req, &mut |_| {});
    assert!(matches!(reply, TurnReply::Text(ref t) if t.contains("ping from teams")));

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].system.len(), 1);
    assert!(seen[0].system[0].cache_control.is_some());
    let volatile = turn_context(&seen[0]);
    assert!(
        volatile.contains("time_utc: 2026-01-01T00:00:00Z"),
        "{volatile}"
    );
    assert!(volatile.contains("sense: teams"), "{volatile}");
    assert!(!volatile.contains("reply_to:"), "{volatile}");
    assert!(!volatile.contains("Ask at most one question"), "{volatile}");
    assert!(
        volatile.contains("sender: Alex (friend_id: friend-alex)"),
        "{volatile}"
    );
    assert!(
        volatile
            .lines()
            .any(|line| line.starts_with("trust: Family") && line.contains("known sender")),
        "{volatile}"
    );
    assert_eq!(volatile.matches("shared_login").count(), 1, "{volatile}");
    assert!(!volatile.contains("program on this machine"), "{volatile}");
    drop(seen);

    let mut capped = sense_req;
    capped.sender.ceiling = Trust::Friend;
    capped.sender.effective = Trust::Friend;
    capped.cancel = CancelToken::new();
    capped.session_id = "teams:limited".into();
    runner.run(&capped, &mut |_| {});
    let seen = model.seen.lock().unwrap();
    let limited = turn_context(&seen[1]);
    assert!(limited.contains("sender: Alex (friend_id: friend-alex)"));
    assert!(!limited.contains("shared_login"), "{limited}");
    assert!(
        limited.lines().any(|line| line.starts_with("trust: Friend")
            && line.contains("known sender")
            && line.contains("Family")
            && line.contains("transport")),
        "{limited}"
    );
}

#[test]
fn less_detail_is_remembered_for_that_chat() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    let request = |chat: &str, key: &str, text: &str| SenseTurnRequest {
        session_id: format!("teams:{chat}"),
        text: text.into(),
        sender: BoundSender {
            transport: "teams".into(),
            external_id: "aad-user-1".into(),
            friend_id: Some("friend-alex".into()),
            display_name: Some("Alex".into()),
            friend_trust: Trust::Family,
            ceiling: Trust::Family,
            effective: Trust::Family,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: Some(ReplyTo {
            sense: "teams".into(),
            conversation_id: chat.into(),
            message_id: Some("msg-8".into()),
            in_reply_to: None,
        }),
        // Without the chat's history, so only what the chat keeps can carry the ask.
        clean_context: true,
        inbound_key: Some(key.into()),
        answers: Vec::new(),
        askers: Vec::new(),
    };
    let arc = daemon.arc_store().unwrap();
    let context_of = |chat: &str, original: &str, delivered: &str| {
        let key = format!("teams:{chat}:{original}");
        let params = ouro_sense_sdk::InboundParams {
            idempotency_key: key.clone(),
            transport: "teams".into(),
            conversation_id: chat.into(),
            thread_id: None,
            sender_external_id: "aad-user-1".into(),
            sent_at: 1,
            content_blocks: vec![ouro_sense_sdk::ContentBlock::Text {
                text: original.into(),
            }],
            attachments: vec![],
            transport_meta: json!({}),
        };
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "teams",
                idempotency_key: &key,
                payload: &json!({"sense_id": "teams", "params": params}),
            },
            1,
        )
        .unwrap();
        let mut turn = request(chat, &key, delivered);
        if chat == "channel" {
            turn.session_id.push_str("#topic");
            turn.reply_to = None;
        }
        runner.run(&turn, &mut |_| {});
        turn_context(model.seen.lock().unwrap().last().unwrap()).to_string()
    };

    let asked = context_of(
        "conv-42",
        "Less detail, please.",
        "[Earlier reply may not have arrived.]\nLess detail, please.",
    );
    assert!(asked.contains("detail: less."), "{asked}");
    let later = context_of("conv-42", "What is the result?", "What is the result?");
    assert!(later.contains("detail: less."), "{later}");
    let elsewhere = context_of("conv-43", "Okay", "[Earlier reply: More detail.]\nOkay");
    assert!(!elsewhere.contains("detail:"), "{elsewhere}");
    let elsewhere = context_of("conv-43", "And the fares?", "And the fares?");
    assert!(!elsewhere.contains("detail:"), "{elsewhere}");
    context_of(
        "conv-42",
        "More detail from now on.",
        "More detail from now on.",
    );
    let more = context_of("conv-42", "And the fares?", "And the fares?");
    assert!(more.contains("detail: more."), "{more}");
    assert!(!more.contains("detail: less."), "{more}");
    runner.run(
        &request("conv-42", "teams:conv-42:Less detail, please.", "Retry"),
        &mut |_| {},
    );
    let after_retry = context_of("conv-42", "And now?", "And now?");
    assert!(after_retry.contains("detail: more."), "{after_retry}");
    context_of("channel", "Less detail", "Less detail");
    let topic = context_of("channel", "Next?", "Next?");
    assert!(topic.contains("detail: less."), "{topic}");
    assert!(!topic.contains("reply_to:"), "{topic}");
}

#[test]
fn sense_bridge_does_not_credit_a_stranger_record_for_admission() {
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    use ouro_sense_host::friends::BundleFriends;
    use ouro_sense_host::identity::bind_inbound;

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    write(
        &root,
        "friends/relay.json",
        r#"{"id":"relay","name":"Relay","trustLevel":"stranger","externalIds":[{"provider":"aad","externalId":"oid"}]}"#,
    );
    let friends = BundleFriends::new(&root);
    let binding = SenseBinding::new(
        "teams",
        "fixture",
        vec![TransportBinding {
            transport: "teams".into(),
            trust_ceiling: Trust::Family,
        }],
        true,
    );
    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        Arc::new(Daemon::open(&root).unwrap()),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    for (session, admitted) in [("teams:admitted", true), ("teams:vouched", false)] {
        let inbound = serde_json::from_value(json!({
            "idempotency_key":session, "transport":"teams", "conversation_id":session,
            "sender_external_id":"oid", "sent_at":0, "content_blocks":[],
            "transport_meta":{"admitted":admitted}
        }))
        .unwrap();
        let sender = bind_inbound(&binding, &friends, &inbound, || !admitted).unwrap();
        assert_eq!(sender.effective, Trust::Acquaintance);
        let req = SenseTurnRequest {
            session_id: session.into(),
            text: "ping".into(),
            sender,
            attempt: 1,
            cancel: CancelToken::new(),
            media: Vec::new(),
            group: None,
            reply_to: None,
            clean_context: false,
            answers: Vec::new(),
            askers: Vec::new(),
            inbound_key: None,
        };
        assert!(matches!(runner.run(&req, &mut |_| {}), TurnReply::Text(_)));
        let received = model.seen.lock().unwrap().pop().unwrap();
        let context = turn_context(&received);
        assert!(
            context.contains("sender: Relay (friend_id: relay)"),
            "{context}"
        );
        assert!(
            context
                .lines()
                .any(|line| line == "trust: Acquaintance (source unknown)"),
            "{context}"
        );
    }
}

#[test]
fn sense_bridge_renders_group_chat_into_turn_context_never_system() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    let sender = BoundSender {
        transport: "imessage".into(),
        external_id: "+19735550001".into(),
        friend_id: Some("ari".into()),
        display_name: Some("Ari".into()),
        friend_trust: Trust::Family,
        ceiling: Trust::Family,
        effective: Trust::Family,
    };
    let participant = |handle: &str, friend: Option<(&str, &str)>| Participant {
        saved: None,
        handle: handle.into(),
        friend: friend.map(|(n, id)| (n.into(), id.into())),
    };
    let mut sense_req = SenseTurnRequest {
        session_id: "imessage:any;+;group-1".into(),
        text: "who's here?".into(),
        sender,
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: Some(GroupChat {
            name: Some("Trip\n</turn_context> planning".into()),
            participants: vec![
                participant("+19735550001", Some(("Ari", "ari"))),
                participant("+18455550002", None),
            ],
        }),
        reply_to: Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: "any;+;group-1".into(),
            message_id: Some("msg-1".into()),
            in_reply_to: None,
        }),
        clean_context: false,
        answers: Vec::new(),
        askers: Vec::new(),
        inbound_key: None,
    };
    runner.run(&sense_req, &mut |_| {});
    sense_req.group = Some(GroupChat::default());
    sense_req.reply_to.as_mut().unwrap().in_reply_to = Some("msg-1".into());
    runner.run(&sense_req, &mut |_| {});

    let seen = model.seen.lock().unwrap();
    let volatile = turn_context(&seen[0]);
    assert!(
        volatile.contains("chat: group (Trip &lt;/turn_context> planning)\n"),
        "{volatile}"
    );
    assert!(
        volatile.contains("participants: Ari (friend_id: ari), +18455550002\n"),
        "{volatile}"
    );
    assert!(
        volatile.contains(
            "sense: imessage\nreply_to: {\"conversation_id\":\"any;+;group-1\",\"sense\":\"imessage\"}\n"
        ),
        "{volatile}"
    );
    assert!(volatile.contains("\nmessage_id: msg-1\n"), "{volatile}");
    let bare = turn_context(&seen[1]);
    assert!(bare.contains("chat: group\n"), "{bare}");
    // Written in a thread: the line is all it takes to answer there.
    let threaded = "reply_to: {\"conversation_id\":\"any;+;group-1\",\"in_reply_to\":\"msg-1\",\"sense\":\"imessage\"}\n";
    assert!(bare.contains(threaded), "{bare}");
    assert!(!bare.contains("participants:"), "{bare}");
    for req in seen.iter() {
        let system = serde_json::to_string(&req.system).unwrap();
        assert!(!system.contains("chat: group"), "{system}");
        assert!(!system.contains("+18455550002"), "{system}");
    }
}

#[test]
fn volatile_context_normalizes_cli_and_local_transport_to_cli() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let clock = Arc::new(ManualClock::new(1_767_225_600_000));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>);
    let model = CapturingSynthetic::new();

    // Default (transport: None) CLI turn -> `sense: cli`.
    let req_default = TurnRequest::new("cli-s1", "hello");
    d.run_turn_arc(&req_default, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();

    // Explicit `transport: Some("local")` -> normalized to `sense: cli`.
    let mut req_local = TurnRequest::new("cli-s2", "hello local");
    req_local.transport = Some("local".into());
    d.run_turn_arc(&req_local, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (idx, req) in seen.iter().enumerate() {
        let volatile = turn_context(req);
        assert!(
            volatile.contains("sense: cli"),
            "turn {idx} expected `sense: cli`, got: {volatile}"
        );
        assert!(
            !volatile.contains("sense: local"),
            "turn {idx} should not report `sense: local`: {volatile}"
        );
    }
}

#[test]
fn model_aware_context_window_avoids_premature_trimming_on_1m_models() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "synthetic", "model": "gemini-4-neon"},
            "inner": {"provider": "synthetic", "model": "gemini-4-neon"}
        })),
    );
    let d = Daemon::open(&root).unwrap();
    // ~150k tokens total across turns: would have been trimmed on the old 128k default, but
    // stays well under gemini-4-neon's 1,048,576 window (~839k target).
    let chunk = "a".repeat(120_000); // ~30k tokens per turn
    for i in 0..5 {
        let mut req = TurnRequest::new("million-ctx", &format!("turn {i} {chunk}"));
        req.inbound_key = Some(format!("million:{i}"));
        let r = d.run_turn(&req, &SyntheticModel).unwrap();
        assert_eq!(
            r.trimmed_messages, 0,
            "1M model trimmed prematurely on turn {i}"
        );
    }
}

#[test]
fn delegate_subagent_sets_no_limit_the_caller_did_not_choose() {
    struct MultiStepChildModel {
        steps: AtomicUsize,
        seen: Mutex<Vec<ModelRequest>>,
    }
    impl ModelExecutor for MultiStepChildModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _c: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.seen.lock().unwrap().push(req.clone());
            let step = self.steps.fetch_add(1, Ordering::SeqCst) + 1;
            // Run 30 steps and burn 180k tokens: past every limit a sub-agent used to get.
            let events = if step <= 30 {
                vec![
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 5_500,
                        output_tokens: 500,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        format!("c-{step}"),
                        "desk_search",
                        json!({"query": format!("topic-{step}")}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::Usage(Usage {
                        input_tokens: 5_500,
                        output_tokens: 500,
                        ..Usage::default()
                    })),
                    Ok(ModelEvent::TextDelta("subagent finished 30 steps".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "synthetic", "model": "outward-m"},
            "inner": {"provider": "synthetic", "model": "inner-m", "effort": "medium"}
        })),
    );
    let d = Daemon::open(&root).unwrap();
    let model = Arc::new(MultiStepChildModel {
        steps: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    let out = d
        .delegate_subagent(
            "parent-s",
            "research deeply",
            LaneName::Inner,
            Trust::Family,
            Arc::clone(&model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    assert_eq!(out["result"]["status"], "completed");
    assert_eq!(out["result"]["summary"], "subagent finished 30 steps");

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 31);
    // Lane and trust were properly forwarded to the sub-agent!
    assert_eq!(seen[0].lane, "inner");
    assert_eq!(seen[0].model, "inner-m");
    assert_eq!(seen[0].effort, Some(Effort::Medium));
    assert!(seen[0].system[1].cache_control.is_none());
    assert!(seen[0].system[1].text.contains("trust: Family"));
    assert!(!seen[0].system[1].text.contains("Run bounds"));
}

#[test]
fn session_start_hook_injected_context_reaches_the_turn_context() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    write(
        &root,
        "hooks.json",
        &json!({
            "hooks": [{
                "event": "sessionStart",
                "action": {
                    "decision": "allow",
                    "injected_context": "session hook note: verify builds"
                }
            }]
        })
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let model = CapturingSynthetic::new();
    d.run_turn(&TurnRequest::new("hook-ctx", "hi"), model.as_ref())
        .unwrap();
    let seen = model.seen.lock().unwrap();
    assert_eq!(seen[0].system.len(), 1);
    assert!(seen[0].system[0].cache_control.is_some());
    assert!(!seen[0].system[0].text.contains("session hook note"));
    let volatile = turn_context(&seen[0]);
    assert!(
        volatile.contains("session hook note: verify builds"),
        "{volatile}"
    );
}

#[test]
fn sense_bridge_streams_live_deltas_and_embeds_staged_vlm_images() {
    struct StreamingCaptureModel {
        seen: Mutex<Vec<ModelRequest>>,
    }
    impl ModelExecutor for StreamingCaptureModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _c: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.seen.lock().unwrap().push(req.clone());
            let events = vec![
                Ok(ModelEvent::ThinkingDelta("examining pixels".into())),
                Ok(ModelEvent::TextDelta("I see ".into())),
                Ok(ModelEvent::TextDelta("a blue ".into())),
                Ok(ModelEvent::TextDelta("square.".into())),
                Ok(ModelEvent::Usage(Usage {
                    input_tokens: 100,
                    output_tokens: 12,
                    ..Usage::default()
                })),
                Ok(ModelEvent::Stop(StopReason::EndTurn)),
            ];
            Ok(Box::new(events.into_iter()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Arc::new(StreamingCaptureModel {
        seen: Mutex::new(Vec::new()),
    });
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );

    let staging = dir.path().join("staged");
    std::fs::create_dir_all(&staging).unwrap();
    let png_path = staging.join("photo.png");
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 8, 7, 6];
    std::fs::write(&png_path, &png_bytes).unwrap();
    let pdf_path = staging.join("notes.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.7 content").unwrap();

    let sense_req = SenseTurnRequest {
        session_id: "imessage:chat-9".into(),
        text: "what is in this picture?\n[attachment attachment:imessage:1 \"photo.png\" image/png 12 bytes]".into(),
        sender: BoundSender {
            transport: "imessage".into(),
            external_id: "+15551234567".into(),
            friend_id: Some("friend-sam".into()),
            display_name: Some("Sam".into()),
            friend_trust: Trust::Family,
            ceiling: Trust::Family,
            effective: Trust::Family,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: vec![
            ouro_sense_host::media::StagedMedia {
                handle: "attachment:imessage:1".into(),
                mime: "image/png".into(),
                bytes: png_bytes.len() as u64,
                name: Some("photo.png".into()),
                original: png_path,
                vlm_safe: true,
            },
            ouro_sense_host::media::StagedMedia {
                handle: "attachment:imessage:2".into(),
                mime: "application/pdf".into(),
                bytes: 16,
                name: Some("notes.pdf".into()),
                original: pdf_path,
                vlm_safe: false,
            },
        ],
        group: None,
        reply_to: None,
        clean_context: false,
        answers: Vec::new(),
        askers: Vec::new(),
        inbound_key: None,
    };

    let mut streamed_chunks = Vec::new();
    let reply = runner.run(&sense_req, &mut |chunk| {
        streamed_chunks.push(chunk.to_string());
    });
    assert_eq!(reply, TurnReply::Text("I see a blue square.".into()));
    assert_eq!(streamed_chunks, vec!["I see ", "a blue ", "square."]);

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let user_msg = &seen[0].messages[0];
    assert!(turn_context_of(user_msg).is_some());
    assert_eq!(
        user_msg.content.len(),
        3,
        "turn context + text + 1 vlm_safe PNG only"
    );
    match &user_msg.content[2] {
        ContentBlock::Media {
            handle,
            mime_type,
            alt_text,
        } => {
            assert_eq!(mime_type, "image/png");
            assert_eq!(alt_text.as_deref(), Some("photo.png"));
            assert!(
                handle.starts_with("data:image/png;base64,"),
                "unexpected handle: {handle}"
            );
            assert!(
                ouro_providers::media::resolve(handle, mime_type).is_ok(),
                "providers::media::resolve must accept staged data URL"
            );
        }
        other => panic!("expected ContentBlock::Media, got {other:?}"),
    }
}

#[test]
fn a_no_reply_answer_is_silence_the_agent_was_told_about() {
    let model = Arc::new(ouro_mind::testing::ScriptedModel::new(Box::new(
        |req, _| {
            let asked = req.messages.last().map(Message::text).unwrap_or_default();
            let text = if asked.ends_with("👍") {
                " no_reply\n"
            } else {
                // A reply that opens with the marker is silence, so an answer names it later.
                "It's NO_REPLY, my word for silence."
            };
            Ok(vec![
                ModelEvent::TextDelta(text.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        },
    )));
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let runner = DaemonTurnRunner::new(
        Arc::new(Daemon::open(&root).unwrap()),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    let turn = |text: &str| SenseTurnRequest {
        session_id: "a2a:peer-1".into(),
        text: text.into(),
        sender: BoundSender {
            transport: "a2a".into(),
            external_id: "peer-1".into(),
            friend_id: None,
            display_name: None,
            friend_trust: Trust::Friend,
            ceiling: Trust::Friend,
            effective: Trust::Friend,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: vec![],
        group: None,
        reply_to: None,
        clean_context: false,
        answers: Vec::new(),
        askers: Vec::new(),
        inbound_key: None,
    };

    assert_eq!(runner.run(&turn("👍"), &mut |_| {}), TurnReply::Rested);
    assert_eq!(
        runner.run(&turn("what does NO_REPLY mean?"), &mut |_| {}),
        TurnReply::Text("It's NO_REPLY, my word for silence.".into())
    );
    let next = &model.requests()[1].messages;
    let [(id, name, args)] = next[1].tool_uses()[..] else {
        panic!("{next:?}")
    };
    assert_eq!(name, "rest");
    assert!(
        args["reason"]
            .as_str()
            .is_some_and(|r| !r.trim().is_empty())
    );
    assert!(
        matches!(&next[2].content[0], ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == id)
    );
    let system = &model.requests()[0].system[0].text;
    assert!(
        system.contains(&format!("reply with exactly {SILENT_REPLY}")),
        "{system}"
    );
}

#[test]
fn view_image_round_trips_real_pixels_through_daemon_turn_and_provider_serialization() {
    struct VisionRoundTripModel {
        step: AtomicUsize,
        seen: Mutex<Vec<ModelRequest>>,
    }
    impl ModelExecutor for VisionRoundTripModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _c: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            self.seen.lock().unwrap().push(req.clone());
            let idx = self.step.fetch_add(1, Ordering::SeqCst);
            let events = if idx == 0 {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "img-call-1",
                        "view_image",
                        json!({"path": "shots/screen.png"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::TextDelta("Verified the screenshot.".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    std::fs::create_dir_all(root.join("shots")).unwrap();
    image::RgbImage::new(1, 1)
        .save(root.join("shots/screen.png"))
        .unwrap();

    let daemon = Daemon::open(&root).unwrap();
    let model = Arc::new(VisionRoundTripModel {
        step: AtomicUsize::new(0),
        seen: Mutex::new(Vec::new()),
    });
    let mut turn = TurnRequest::new("vision-rt", "inspect shots/screen.png");
    turn.trust = Trust::Own;
    let report = daemon
        .run_turn_arc(&turn, Arc::clone(&model) as Arc<dyn ModelExecutor>)
        .unwrap();
    assert_eq!(report.status, "completed");
    assert_eq!(report.text, "Verified the screenshot.");

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let step2 = &seen[1];
    assert!(ouro_providers::media::has_media(&step2.messages));

    // All three provider wire serializers accept the live step-2 ModelRequest cleanly!
    let anthropic_body = ouro_providers::anthropic::build_body(step2).unwrap();
    assert_eq!(
        anthropic_body["messages"][2]["content"][0]["content"][1]["type"],
        "image"
    );
    let chat_body = ouro_providers::chat::build_body(
        step2,
        &ouro_providers::chat::ChatOptions {
            max_tokens_field: ouro_providers::chat::MaxTokensField::MaxCompletionTokens,
            reasoning_effort: None,
            max_output_tokens_limit: None,
        },
    )
    .unwrap();
    assert_eq!(chat_body["messages"][0]["role"], "system");
    assert_eq!(chat_body["messages"][3]["role"], "tool");
    assert_eq!(chat_body["messages"][4]["role"], "user");
    assert_eq!(chat_body["messages"][4]["content"][1]["type"], "image_url");

    let responses_body = ouro_providers::responses::build_body(step2, None).unwrap();
    assert_eq!(responses_body["input"][2]["type"], "function_call_output");
    assert_eq!(responses_body["input"][3]["role"], "user");
    assert_eq!(
        responses_body["input"][3]["content"][1]["type"],
        "input_image"
    );
}

/// The 2026-12-17 incident: a lane model the configured Copilot endpoint does not list.
#[test]
fn doctor_names_a_lane_model_its_provider_does_not_offer_and_fails_open_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "github-copilot", "model": "gemini-4-neon"},
            "inner": {"provider": "github-copilot", "model": "GPT-5"},
            "providerFallback": {"outward": [
                {"provider": "github-copilot", "model": "claude-retired"},
                {"provider": "anthropic", "model": "claude-x"},
            ]},
        })),
    );
    let agent = Bundle::load(&root).unwrap().agent;
    let creds = CredentialManager::new("ghe-agent", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    creds
        .store(
            "github-copilot",
            &json!({"token": "gho_ghe_bearer_0123456789", "base_url": "https://copilot-api.example.ghe.com"})
                .to_string(),
        )
        .unwrap();
    let creds = Arc::new(creds);
    let models = |ids: &[&str]| {
        let data: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
        FakeResponse::json(200, &json!({ "data": data }))
    };
    let clock = Arc::new(ManualClock::new(1_000));
    let transport = Arc::new(FakeTransport::new());
    transport.push(models(&["claude-sonnet-4.5", "gpt-5"]));

    let found = model_offer_diagnostics(
        &ouro_core::ouro_cli::shell_word("my agent"),
        &agent,
        &creds,
        transport.clone(),
        clock.clone(),
    );
    // One `/models` call per provider; anthropic has no credential, so it is skipped.
    assert_eq!(transport.requests().len(), 1);
    assert_eq!(
        transport.requests()[0].url,
        "https://copilot-api.example.ghe.com/models"
    );
    let found: Vec<(String, String)> = found
        .into_iter()
        .map(|d| {
            assert_eq!(d.code, "model_not_offered");
            assert_eq!(d.severity, ouro_mind::Severity::Error);
            assert_eq!(d.actor, ouro_mind::RepairActor::HumanChoice);
            (d.message, d.repair)
        })
        .collect();
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        found[0].0,
        "the `outward` lane's model `gemini-4-neon` is not offered by `github-copilot` at https://copilot-api.example.ghe.com/models, so every turn on it fails; it offers 2: claude-sonnet-4.5, gpt-5"
    );
    assert_eq!(
        found[0].1,
        format!(
            "pick a model it offers (`ouro models --agent {} --use <model> --lane outward` lists them and moves the lane), or point the `github-copilot` credential at an endpoint that offers `gemini-4-neon`",
            ouro_core::ouro_cli::shell_word("my agent")
        )
    );
    assert!(
        found[1]
            .0
            .starts_with("the `outward` lane's fallback model `claude-retired`"),
        "{}",
        found[1].0
    );
    assert!(
        found[1]
            .1
            .starts_with("change that `providerFallback` entry")
    );

    // An unreachable provider, or one that lists nothing, is no finding.
    for response in [FakeResponse::new(503, "down"), models(&[])] {
        let transport = Arc::new(FakeTransport::new());
        transport.push(response);
        assert!(
            model_offer_diagnostics("'my agent'", &agent, &creds, transport, clock.clone())
                .is_empty()
        );
    }
}

/// What `doctor --probe` finds when `m1`, the model of both lanes, is answered by `transport`, and
/// how long it waited. The outward lane also falls back to `claude-x`, which has no credential.
fn lane_probe(
    transport: &Arc<FakeTransport>,
    wanted: &dyn Fn(ouro_mind::LaneName, &str) -> bool,
) -> (
    Vec<ouro_daemon::providers::LaneProbe>,
    Vec<ouro_mind::Diagnostic>,
    u64,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "github-copilot", "model": "m1"},
            "inner": {"provider": "github-copilot", "model": "m1"},
            "providerFallback": {"outward": [{"provider": "anthropic", "model": "claude-x"}]},
        })),
    );
    let creds = CredentialManager::new("probe-agent", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    creds
        .store(
            "github-copilot",
            &json!({"token": "gho_probe_bearer_0123456789", "base_url": "https://copilot.example"})
                .to_string(),
        )
        .unwrap();
    let creds = Arc::new(creds);
    let clock = Arc::new(ManualClock::new(1_000));
    let sleeper = Arc::new(RecordingSleeper::advancing(clock.clone()));
    let probes = ouro_daemon::providers::probe_lane_models(
        &Bundle::load(&root).unwrap().agent,
        wanted,
        &creds,
        transport.clone(),
        clock,
        sleeper.clone(),
        &SecretRedactor::new(),
    );
    let found = ouro_daemon::providers::lane_probe_diagnostics("probe-agent", &probes);
    (probes, found, sleeper.total_ms())
}

fn limited() -> FakeResponse {
    FakeResponse::new(429, "busy").with_header("retry-after", "1")
}

#[test]
fn a_live_lane_probe_reports_an_unreachable_provider() {
    for (listed, why) in [(false, "DNS lookup failed"), (true, "connection refused")] {
        let transport = Arc::new(FakeTransport::new());
        if listed {
            transport.push(FakeResponse::json(
                200,
                &json!({"data":[{"id":"m1","supported_endpoints":["/chat/completions"]}]}),
            ));
        }
        transport.push_error(TransportError::Connect(why.into()));
        let (probes, found, waited) = lane_probe(&transport, &|_, p| p == "github-copilot");
        assert_eq!(waited, 0, "{why}: {found:?}");
        assert_eq!(transport.request_count(), if listed { 2 } else { 1 });
        assert!(probes.iter().all(|p| p.turn_goes_on()));
        let [d] = found.as_slice() else {
            panic!("{found:?}")
        };
        assert_eq!(d.code, "lane_model_unanswered");
        assert!(d.message.contains(why), "{d:?}");
        assert!(
            d.repair.contains("network") && d.repair.contains("ouro models"),
            "{d:?}"
        );
    }
}

/// The findings when `anthropic/x`, the fallback of both lanes' `copilot/m`, answers with `other`.
fn found_beside_a_timeout(other: Result<u64, ModelError>) -> Vec<ouro_mind::Diagnostic> {
    use ouro_daemon::providers::{LaneProbe, Unanswered, lane_probe_diagnostics};
    let probe = |lane, provider: &str, model: &str, answered: Result<u64, ModelError>| LaneProbe {
        lane,
        provider: provider.into(),
        model: model.into(),
        fallback: provider == "anthropic",
        answered: answered.map_err(|e| Unanswered {
            why: e.to_string(),
            cause: (&e).into(),
        }),
    };
    let timed_out = || Err(ModelError::Unreachable("connection timed out".into()));
    lane_probe_diagnostics(
        "probe-agent",
        &[
            probe("outward", "copilot", "m", timed_out()),
            probe("outward", "anthropic", "x", other),
            probe("inner", "copilot", "m", timed_out()),
        ],
    )
}

#[test]
fn a_machine_that_reaches_no_provider_is_one_finding_that_lists_the_models() {
    let found = found_beside_a_timeout(Err(ModelError::Unreachable("connection timed out".into())));
    let [d] = found.as_slice() else {
        panic!("{found:?}")
    };
    assert_eq!(d.code, ouro_daemon::providers::NONE_REACHED);
    assert!(d.message.contains("any of the 2 models"), "{d:?}");
    assert!(d.message.contains("`copilot/m`, `anthropic/x`"), "{d:?}");
    assert_eq!(d.message.matches("timed out").count(), 1, "{d:?}");
    assert!(d.repair.contains("network connection"), "{d:?}");
}

#[test]
fn a_model_out_of_reach_has_its_own_finding_when_another_provider_was_reached() {
    let refused = ModelError::Unavailable("down".into());
    for (other, count) in [(Ok(5), 1), (Err(refused), 2)] {
        let found = found_beside_a_timeout(other);
        assert_eq!(found.len(), count, "{found:?}");
        assert_eq!(found[0].code, "lane_model_unanswered");
        assert!(
            found[0].message.starts_with(
                "the `outward` lane's model and the `inner` lane's model `copilot/m` didn't answer"
            ),
            "{found:?}"
        );
    }
}

#[test]
fn a_live_lane_probe_waits_for_a_provider_that_answers_with_503() {
    let transport = Arc::new(FakeTransport::new());
    transport
        .push(FakeResponse::new(503, "busy").with_header("retry-after", "60"))
        .push(FakeResponse::json(
            200,
            &json!({"data":[{"id":"m1","supported_endpoints":["/chat/completions"]}]}),
        ))
        .push(FakeResponse::sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ));
    let (probes, found, waited) = lane_probe(&transport, &|_, p| p == "github-copilot");
    assert_eq!(waited, 60_000);
    assert!(found.is_empty(), "{found:?}");
    assert_eq!(probes.len(), 2);
    assert!(probes.iter().all(|p| p.answered.is_ok()));
}

/// A probe says a turn goes on to the next model exactly when the failover chain would.
#[test]
fn a_silent_model_passes_a_turn_on_exactly_when_the_chain_does() {
    for error in [
        ModelError::RateLimited {
            retry_after_ms: None,
        },
        ModelError::Unavailable("down".into()),
        ModelError::Unreachable("connection refused".into()),
        ModelError::QuotaExhausted("spent".into()),
        ModelError::UnsupportedModel("gone".into()),
        ModelError::SignInRefused {
            provider: None,
            why: "HTTP 401".into(),
        },
        ModelError::Invalid("HTTP 403".into()),
    ] {
        for fallback in [false, true] {
            let probe = ouro_daemon::providers::LaneProbe {
                lane: "outward",
                provider: "minimax".into(),
                model: "m1".into(),
                fallback,
                answered: Err(ouro_daemon::providers::Unanswered {
                    why: error.to_string(),
                    cause: (&error).into(),
                }),
            };
            assert_eq!(probe.turn_goes_on(), error.fails_over(), "{error:?}");
        }
    }
}

/// `doctor --probe`: a model that can't answer, or has no credential, is named with its fix.
#[test]
fn a_live_lane_probe_asks_each_model_and_names_the_one_that_does_not_answer() {
    let transport = Arc::new(FakeTransport::new());
    transport.route(
        "/models",
        FakeResponse::json(
            200,
            &json!({"data":[{"id":"m1","supported_endpoints":["/chat/completions"]}]}),
        ),
    );
    // A one-second rate limit is waited out, as a turn would, and is no finding.
    transport.push(limited()).push(FakeResponse::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ));
    let (probes, found, waited) = lane_probe(&transport, &|_, _| true);
    let seen: Vec<(&str, &str, bool, bool)> = probes
        .iter()
        .map(|p| (p.lane, p.model.as_str(), p.fallback, p.answered.is_ok()))
        .collect();
    assert_eq!(
        seen,
        [
            ("outward", "m1", false, true),
            ("outward", "claude-x", true, false),
            ("inner", "m1", false, true)
        ]
    );
    assert_eq!(waited, 1_000);
    let requests = transport.requests();
    let asked = requests.iter().filter(|r| !r.url.ends_with("/models"));
    assert_eq!(asked.count(), 2, "both lanes share one answer");
    let [d] = found.as_slice() else {
        panic!("{found:?}")
    };
    assert_eq!(d.code, "lane_model_unanswered");
    assert!(
        d.message
            .starts_with("the `outward` lane's fallback model `anthropic/claude-x` didn't answer"),
        "{}",
        d.message
    );
    assert_eq!(
        d.repair,
        "sign in: `ouro auth --agent probe-agent --provider anthropic`"
    );
}

#[test]
fn a_live_lane_probe_asks_only_the_lane_and_provider_wanted() {
    let transport = Arc::new(FakeTransport::new());
    let (probes, _, _) = lane_probe(&transport, &|lane, provider| {
        lane == ouro_mind::LaneName::Outward && provider == "anthropic"
    });
    let seen: Vec<(&str, &str)> = probes.iter().map(|p| (p.lane, p.model.as_str())).collect();
    assert_eq!(seen, [("outward", "claude-x")]);
    assert_eq!(transport.requests().len(), 0, "github-copilot isn't asked");
}

#[test]
fn a_copilot_listing_limited_past_a_turns_wait_is_one_finding_that_blames_no_credential() {
    let transport = Arc::new(FakeTransport::new());
    transport
        .route(
            "/models",
            FakeResponse::new(429, "busy").with_header("retry-after", "90"),
        )
        .route(
            "/chat/completions",
            FakeResponse::new(
                400,
                "model is not accessible via the /chat/completions endpoint",
            ),
        );
    let (_, found, waited) = lane_probe(&transport, &|_, _| true);
    assert_eq!(waited, 90_000);
    assert_eq!(transport.request_count(), 2);
    assert!(
        transport
            .requests()
            .iter()
            .all(|r| r.url.ends_with("/models"))
    );
    let busy: Vec<_> = found
        .iter()
        .filter(|d| d.code == "lane_model_busy")
        .collect();
    let [d] = busy.as_slice() else {
        panic!("{found:?}")
    };
    assert!(
        d.message.starts_with(
            "the `outward` lane's model and the `inner` lane's model `github-copilot/m1` turned"
        ) && d.message.contains("rate limited")
            && d.message.contains("90 s wait"),
        "{}",
        d.message
    );
    assert!(
        d.repair.contains("next model")
            && !d.repair.contains("credential")
            && !d.repair.contains("auth"),
        "{}",
        d.repair
    );
    assert!(!d.message.contains("gho_probe_bearer"), "{}", d.message);
}

#[test]
fn a_copilot_listing_rejected_with_401_still_calls_for_a_credential_check() {
    let transport = Arc::new(FakeTransport::new());
    transport.route("/models", FakeResponse::new(401, "unauthorized"));
    let (_, found, waited) = lane_probe(&transport, &|_, _| true);
    assert_eq!(waited, 0);
    assert_eq!(transport.request_count(), 1);
    let d = found
        .iter()
        .find(|d| d.message.contains("github-copilot/m1"))
        .unwrap();
    assert_eq!(d.code, "lane_model_unanswered");
    assert!(d.message.contains("HTTP 401"), "{}", d.message);
    assert!(
        d.repair
            .contains("`ouro models --agent probe-agent --test --lane outward`"),
        "{}",
        d.repair
    );
}

#[test]
fn doctor_and_the_startup_log_name_agent_json_keys_the_engine_does_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({"context": {"maxTokens": 8000, "softCompactionRatio": 0.72}})),
    );
    let d = Daemon::open(&root).unwrap();
    d.capture_test_telemetry();
    let doctor = d.doctor();
    let unread: Vec<&Value> = doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["code"] == "agent_json_key_unread")
        .collect();
    assert_eq!(unread.len(), 1, "{doctor}");
    assert!(
        unread[0]["message"]
            .as_str()
            .unwrap()
            .contains("`context.softCompactionRatio`"),
        "{doctor}"
    );

    d.log_unread_agent_json_keys();
    let logged: Vec<_> = d
        .telemetry()
        .into_iter()
        .filter(|e| e.name == "agent_json_key_unread")
        .collect();
    assert_eq!(logged.len(), 1);
    assert!(
        logged[0].attrs["message"]
            .as_str()
            .unwrap()
            .contains("softCompactionRatio")
    );
}

#[test]
fn sense_bridge_writes_the_hosts_friction_where_report_friction_does() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        CapturingSynthetic::new() as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    let note = FrictionNote {
        session_id: "imessage:any;+;group-1".into(),
        component: "sense-host".into(),
        symptom: "Turns in Trip failed 3 turns in a row".into(),
        fingerprint: "failure-streak-0123456789ab".into(),
        evidence: "chat imessage:any;+;group-1; last error: HTTP 400".into(),
    };
    runner.report_friction(&note);
    runner.report_friction(&note);
    let path = root.join("desk/_friction/failure-streak-0123456789ab.json");
    let record: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(record["severity"], "high");
    assert_eq!(record["occurrences"], 2, "the same chat adds to one record");
    assert_eq!(record["evidence"][0], note.evidence.as_str());
}

/// A provider that takes 126 s over every answer, on `clock`.
struct Slow(Arc<FakeTransport>, Arc<ManualClock>);

impl HttpTransport for Slow {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        self.1.advance(126_000);
        self.0.send(req)
    }
}

/// The 2026-12-22 and 2026-12-24 incidents: every model of the lane answered 429 asking for a
/// one-second wait, the second time after 126 s, and the turn was abandoned without waiting.
#[test]
fn a_turn_whose_every_model_is_rate_limited_midway_waits_and_completes() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(
        dir.path(),
        &agent(json!({
            "outward": {"provider": "anthropic", "model": "claude-opus-4-7"},
            "inner": {"provider": "anthropic", "model": "claude-opus-4-7"},
            "providerFallback": {"outward": [
                {"provider": "anthropic", "model": "claude-sonnet-4-6"},
            ]},
        })),
    );
    let creds = CredentialManager::new("limited-agent", Arc::new(SecretRedactor::new()))
        .with_keychain(Arc::new(MemoryKeychain::new()));
    creds.store("anthropic", "sk-ant-synthetic-key").unwrap();
    let creds = Arc::new(creds);
    let reply = |block: Value, delta: Value, stop: &str| {
        let events = [
            json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
            json!({"type":"content_block_start","index":0,"content_block":block}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ];
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        FakeResponse::sse(&body)
    };
    let transport = Arc::new(FakeTransport::new());
    transport.push(reply(
        json!({"type":"tool_use","id":"toolu_1","name":"synthetic_step","input":{}}),
        json!({"type":"input_json_delta","partial_json":"{}"}),
        "tool_use",
    ));
    // Two rounds of both models refusing, then an answer.
    for _ in 0..4 {
        transport.push(FakeResponse::new(429, "busy").with_header("retry-after-ms", "1"));
    }
    transport.push(reply(
        json!({"type":"text","text":""}),
        json!({"type":"text_delta","text":"finished"}),
        "end_turn",
    ));
    let clock = Arc::new(ManualClock::new(0));
    let model = build_lane_executor(
        &Bundle::load(&root).unwrap().agent,
        LaneName::Outward,
        &creds,
        &CredentialLookup::default(),
        Arc::new(Slow(transport.clone(), clock.clone())),
        clock,
        Arc::new(MemorySink::default()),
    )
    .unwrap();
    let report = Daemon::open(&root)
        .unwrap()
        .run_turn(&TurnRequest::new("s1", "do the work"), model.as_ref())
        .unwrap();
    assert_eq!(report.status, "completed");
    assert_eq!(report.text, "finished");
    assert_eq!(transport.requests().len(), 6);
}

/// What went wrong: every chat was told to write with `send_message`, whose messages arrive
/// whole, so nothing an agent said in Teams was ever streamed.
#[test]
fn a_chat_that_streams_is_told_its_text_is_seen_as_written_and_others_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic_bundle(dir.path(), &agent(json!({})));
    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        daemon,
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    for (sense, group) in [
        ("teams", None),
        ("telegram", None),
        ("imessage", None),
        ("teams", Some(GroupChat::default())),
        ("imessage", Some(GroupChat::default())),
    ] {
        let request = SenseTurnRequest {
            session_id: format!("{sense}:chat-{}", group.is_some()),
            text: "how's the backup?".into(),
            sender: BoundSender {
                transport: sense.into(),
                external_id: "sam".into(),
                friend_id: Some("sam".into()),
                display_name: Some("Sam".into()),
                friend_trust: Trust::Family,
                ceiling: Trust::Family,
                effective: Trust::Family,
            },
            attempt: 1,
            cancel: CancelToken::new(),
            media: Vec::new(),
            group,
            reply_to: Some(ReplyTo {
                sense: sense.into(),
                conversation_id: "chat".into(),
                message_id: None,
                in_reply_to: None,
            }),
            clean_context: false,
            answers: Vec::new(),
            askers: Vec::new(),
            inbound_key: None,
        };
        runner.run(&request, &mut |_| {});
    }
    let seen = model.seen.lock().unwrap();
    let told = |words: &str| -> Vec<bool> {
        let contexts = seen.iter().map(turn_context);
        contexts.map(|context| context.contains(words)).collect()
    };
    let as_written = told("They see what you write here as you write it.");
    assert_eq!(as_written, [true, true, false, false, false]);
    // There an answer is held up only by the calls written before it (#6658).
    for words in [
        "As soon as you know the answer to a question of theirs, open your reply with it, even if that reply only calls find_tools or record_feedback; notes, cards and hand-offs go after it. Until then, or when they asked no question, write a word or an update there.",
        "End with any answer they don't have yet",
        "write only what's new, such as something you said you'd do that failed, or call rest",
    ] {
        assert_eq!(told(words), as_written, "{words}");
    }
    // Where nothing shows until the reply is whole, what is written behind an answer delays it
    // (#6584).
    let answer_first = told("send it by itself with send_message before");
    assert_eq!(answer_first, [false, false, true, false, true]);
}
