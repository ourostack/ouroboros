//! The vault adapter and the one door for a secret whose words only the agent can identify.

use ouro_arc::ArcStore;
use ouro_core::redact::SecretRedactor;
use ouro_core::{CancelToken, Effect, ToolContext, ToolDescriptor, Trust};
use ouro_sense_host::chat_secrets::ChatSecretVault;
use ouro_vault::AgentVault;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug)]
struct Vault(AgentVault);

// The #6108 worker, 2027-01-01: match the host's existing 30-second vault probe budget,
// so a unavailable vault cannot hold ingress indefinitely. This is a provisional budget.
const VAULT_WAIT: Duration = Duration::from_secs(30);

impl ChatSecretVault for Vault {
    fn save(&self, item: &str, value: &str, cancel: &CancelToken) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("the turn was cancelled before saving".into());
        }
        let (item, value) = (item.to_owned(), value.to_owned());
        self.0
            .within(VAULT_WAIT, move |vault| {
                vault.save_chat_secret(&item, &value)
            })
            .map_err(|e| e.to_string())
    }

    fn read(&self, item: &str, cancel: &CancelToken) -> Result<Option<String>, String> {
        if cancel.is_cancelled() {
            return Err("the turn was cancelled before reading".into());
        }
        let item = item.to_owned();
        self.0
            .within(VAULT_WAIT, move |vault| {
                Ok(vault.item(&item)?.map(|item| item.password.to_string()))
            })
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn vault(bundle: &Path) -> Option<Arc<dyn ChatSecretVault>> {
    AgentVault::of(bundle).map(|vault| Arc::new(Vault(vault)) as Arc<dyn ChatSecretVault>)
}

pub(super) fn descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        "keep_secret",
        "Save exactly the words a person gave you as a password or key, then hide their stored copies only after the vault confirms it. Known key shapes are saved at chat ingress without a model. For a password with no known shape, pass `secret` once, including words read from a quote or image. Do not mark order numbers, commits or ordinary long strings. Give `item` instead to use a saved secret in a later turn; keep it out of replies, notes and files. Tell the person briefly what the result says, including that their own chat app still shows the original. Family trust.",
        json!({
            "type": "object",
            "properties": {
                "secret": {"type": "string", "description": "Exactly the secret, not its surrounding sentence. Mutually exclusive with item."},
                "item": {"type": "string", "description": "The chat-secrets/ vault reference from an earlier save. Mutually exclusive with secret."}
            },
            "additionalProperties": false
        }),
    )
    .with_effect(Effect::Write, false)
    .needing(Trust::Family)
}

pub(super) fn run(
    bundle: &Path,
    store: Option<&ArcStore>,
    redactor: &SecretRedactor,
    host: Option<&ouro_sense_host::host::Host>,
    input: &Value,
    ctx: &ToolContext,
    cancel: &CancelToken,
) -> Result<String, String> {
    if ctx.trust < Trust::Family {
        return Err(
            "`keep_secret` needs Family trust; a stranger cannot change stored conversations"
                .into(),
        );
    }

    let fields = input
        .as_object()
        .ok_or("pass an object with exactly `secret` or `item`")?;
    // Some models fill the field they don't use with "" or null.
    let blank = |value: &Value| value.is_null() || value.as_str().is_some_and(str::is_empty);
    let given: Vec<_> = fields
        .iter()
        .filter(|(key, value)| !(matches!(key.as_str(), "secret" | "item") && blank(value)))
        .collect();
    if given.len() != 1
        || !given
            .iter()
            .all(|(key, value)| matches!(key.as_str(), "secret" | "item") && value.is_string())
    {
        return Err("pass exactly one string field: `secret`, or `item`".into());
    }
    let store = store.ok_or("the store is unavailable; retry `keep_secret` when it is open")?;
    let vault = match host {
        Some(host) => host.chat_secret_vault(),
        None => vault(bundle),
    };
    // The host tries again until every copy is hidden.
    let unfinished = || {
        if let Some(host) = host {
            host.restore_chat_secrets();
        }
    };
    let field = |name: &str| input[name].as_str().filter(|text| !text.is_empty());
    match (field("secret"), field("item")) {
        (Some(secret), None) => {
            let kept = ouro_sense_host::chat_secrets::keep(
                store,
                redactor,
                vault.as_deref(),
                secret,
                cancel,
            );
            if store.chat_cleanup_unfinished().unwrap_or(true) {
                unfinished();
            }
            kept
        }
        (None, Some(item)) if item.starts_with("chat-secrets/") => {
            let vault = vault
                .ok_or("the vault is unavailable; retry `keep_secret` when it is available")?;
            let secret = vault
                .read(item, cancel)?
                .filter(|secret| !secret.is_empty())
                .ok_or("the vault has no usable secret for this item; check the reference from the saved chat")?;
            redactor.add_vault_value(&secret);
            let known = store
                .chat_secret_items()
                .is_ok_and(|items| items.iter().any(|known| known == item));
            let hiding = if known {
                store
                    .register_chat_secret(item, &secret)
                    .and_then(|()| store.recheck_chat_secrets())
            } else {
                store.keep_chat_secret(item, &secret)
            };
            let (hidden, note) = match hiding {
                Ok(()) => (
                    true,
                    "Use this only for what the person asked; do not repeat it.".to_owned(),
                ),
                Err(error) => (
                    false,
                    format!(
                        "The vault item is usable, but local cleanup is incomplete: {}. \
                     Do not say it is hidden. Retry `keep_secret`; use the value only for the person's task.",
                        error.to_string().replace(&secret, "[secret]"),
                    ),
                ),
            };
            if !hidden {
                unfinished();
            }
            Ok(json!({"item":item,"secret":secret,"hidden":hidden,"note":note}).to_string())
        }
        _ => Err("pass either exactly `secret`, or one `chat-secrets/` reference in `item`".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::ToolExecutor;
    use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug, Default)]
    struct FakeVault {
        values: Mutex<BTreeMap<String, String>>,
        unavailable: AtomicBool,
    }

    impl ChatSecretVault for FakeVault {
        fn save(&self, item: &str, value: &str, _: &CancelToken) -> Result<(), String> {
            if self.unavailable.load(Ordering::SeqCst) {
                return Err("synthetic vault unavailable".into());
            }
            self.values
                .lock()
                .unwrap()
                .insert(item.into(), value.into());
            Ok(())
        }

        fn read(&self, item: &str, _: &CancelToken) -> Result<Option<String>, String> {
            Ok(self.values.lock().unwrap().get(item).cloned())
        }
    }

    struct NoModel;

    impl TurnRunner for NoModel {
        fn run(&self, _: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
            panic!("this tool test must not call a model");
        }

        fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
            panic!("this tool test must not call a model");
        }
    }

    #[test]
    fn actual_tool_custody_preserves_use_and_truthful_failure_receipts() {
        fn clear(dir: &Path, secret: &str) -> bool {
            std::fs::read_dir(dir).unwrap().all(|entry| {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    clear(&path, secret)
                } else {
                    !std::fs::read(path)
                        .unwrap()
                        .windows(secret.len())
                        .any(|bytes| bytes == secret.as_bytes())
                }
            })
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let vault = Arc::new(FakeVault::default());
        let redactor = Arc::new(SecretRedactor::new());
        let clock = Arc::new(ouro_core::SystemClock);
        let mut config = ouro_sense_host::config::HostConfig::new(
            "synthetic",
            ouro_sense_host::media::MediaPolicy::new(&dir.path().join("staging")),
        );
        config.chat_vault = Some(vault.clone());
        config.redactor = redactor.clone();
        let host = ouro_sense_host::host::Host::new(ouro_sense_host::host::HostParts {
            config,
            store: (*store).clone(),
            friends: Arc::new(ouro_sense_host::friends::StaticFriends(vec![])),
            runner: Arc::new(NoModel),
            clock: clock.clone(),
            telemetry: Arc::new(ouro_core::telemetry::NullSink),
        });
        let tools = crate::hands::tools::DaemonTools::new(dir.path().to_owned(), clock)
            .with_store(store.clone())
            .with_redactor(redactor)
            .with_sense_host(Arc::new(Mutex::new(Some(host))));
        let ctx = ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "synthetic".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let call = |name: &str, input| {
            tools.execute(
                &ouro_core::ToolCall {
                    id: "synthetic-call".into(),
                    name: name.into(),
                    input,
                },
                &ctx,
            )
        };
        let secret = format!("phrase-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        store
            .put_record("notes", "before", &json!({"text":secret}))
            .unwrap();
        let kept = call("keep_secret", json!({"secret":secret}));
        assert!(!kept.is_error, "the actual custody door failed");
        let kept: Value = serde_json::from_str(&kept.content).unwrap();
        assert!(kept["saved"] == true && kept["hidden"] == true);
        for name in ["desk_record_write", "friend_note_write"] {
            assert!(
                !call(name, json!({"friend":"synthetic","text":secret})).is_error,
                "a late built-in note writer failed"
            );
        }
        store.online_backup_at(2, 2_000).unwrap();
        assert!(
            clear(dir.path(), &secret),
            "an actual-tool derived copy remains"
        );
        let read = call("keep_secret", json!({"item":kept["item"]}));
        assert!(!read.is_error);
        let read: Value = serde_json::from_str(&read.content).unwrap();
        assert!(
            read["secret"] == secret,
            "the later vault value is not usable"
        );

        vault
            .values
            .lock()
            .unwrap()
            .insert("chat-secrets/empty".into(), String::new());
        assert!(
            call("keep_secret", json!({"item":"chat-secrets/empty"})).is_error,
            "an empty vault item was falsely reported usable"
        );

        let retry = format!("retry-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let original = json!({"text":retry});
        store.put_record("notes", "retry", &original).unwrap();
        vault.unavailable.store(true, Ordering::SeqCst);
        assert!(call("keep_secret", json!({"secret":retry})).is_error);
        assert!(store.get_record("notes", "retry").unwrap().unwrap().body == original);
        vault.unavailable.store(false, Ordering::SeqCst);
        assert!(!call("keep_secret", json!({"secret":retry})).is_error);
        assert!(clear(dir.path(), &retry));

        let partial = format!("partial-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
        let mut bytes = vec![0, 0];
        bytes.extend(partial.as_bytes());
        let path = dir.path().join("state").join("synthetic.bin");
        std::fs::write(&path, &bytes).unwrap();
        let kept = call("keep_secret", json!({"secret":partial}));
        assert!(!kept.is_error);
        let kept: Value = serde_json::from_str(&kept.content).unwrap();
        assert!(kept["saved"] == true && kept["hidden"] == false);
        let read = call("keep_secret", json!({"item":kept["item"]}));
        assert!(
            !read.is_error,
            "an incomplete scrub withheld a usable vault item"
        );
        let read: Value = serde_json::from_str(&read.content).unwrap();
        assert!(read["secret"] == partial && read["hidden"] == false);
        assert!(std::fs::read(&path).unwrap() == bytes);
    }

    #[test]
    fn malformed_or_untrusted_calls_cannot_begin_custody() {
        let mut ctx = ToolContext {
            bundle_id: "synthetic".into(),
            session_id: "synthetic".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let redactor = SecretRedactor::new();
        for input in [
            json!(null),
            json!({}),
            json!({"secret":"synthetic","item":1}),
            json!({"secret":"synthetic","other":true}),
            json!({"secret":"synthetic","item":"chat-secrets/synthetic"}),
        ] {
            assert!(
                run(
                    Path::new("synthetic"),
                    None,
                    &redactor,
                    None,
                    &input,
                    &ctx,
                    &CancelToken::new()
                )
                .unwrap_err()
                .starts_with("pass")
            );
        }
        ctx.trust = Trust::Acquaintance;
        assert!(
            run(
                Path::new("synthetic"),
                None,
                &redactor,
                None,
                &json!({"secret":"synthetic"}),
                &ctx,
                &CancelToken::new()
            )
            .unwrap_err()
            .contains("Family trust")
        );
    }
}
