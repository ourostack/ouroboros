//! An agent's vault against a stand-in server, with a vault `ouro` encrypted and one it reads.

use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, AgentVault, StoreKind, Unlocks, VaultErrorKind, copies_key_is_valid};
use serde_json::{Value, json};
use std::time::Duration;

const COPILOT: &str = "providers/github-copilot";
const EMAIL: &str = "ada@ouro.bot";

/// A vault `ouro`'s own TypeScript client encrypted.
fn written_by_ouro() -> Value {
    serde_json::from_str(include_str!("fixtures/written-by-ouro.json")).unwrap()
}

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn password(vault: &AgentVault, name: &str) -> Option<String> {
    let item = vault.item(name).unwrap()?;
    Some(item.password.to_string())
}

/// Shared logins of the account in [`written_by_ouro`], asked by an agent whose own vault names it.
fn sharing(home: &std::path::Path) -> (StandIn, StandIn, AgentVault) {
    let written = written_by_ouro();
    let bitwarden = StandIn::holding(&written);
    let own = StandIn::start(EMAIL, &format!("pw {}", home.display()));
    own.put(
        "ops/bitwarden/ada",
        written["email"].as_str().unwrap(),
        written["password"].as_str().unwrap(),
    );
    own.put("ops/bitwarden/ada/api-key", "user.1", "client-secret");
    let vault = own.vault(home, "ada").with_bitwarden(&bitwarden.url);
    (own, bitwarden, vault)
}

#[test]
fn it_reads_a_vault_ouro_wrote() {
    let (home, server) = (home(), StandIn::holding(&written_by_ouro()));
    let vault = server.vault(home.path(), "ada");
    let plain = vault.item("plain").unwrap().unwrap();
    assert_eq!((&*plain.username, &**plain.password), ("u", "p ü"));
    assert_eq!(password(&vault, "with its own key").as_deref(), Some("p2"));
    assert_eq!(password(&vault, "PascalCase").as_deref(), Some("p3"));
    assert_eq!(password(&vault, "deleted"), None);
    assert_eq!(password(&vault, "npm"), None, "an organization's");
}

#[test]
fn a_chat_secret_is_an_ordinary_vault_item_and_never_replaces_another_value() {
    let (home, server) = (home(), StandIn::start(EMAIL, "fixture"));
    let vault = server.vault(home.path(), "ada");
    let value = format!("phrase-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
    let other = format!("other-{}", ouro_core::random_hex(&ouro_core::OsRng, 24));
    let item = "chat-secrets/synthetic";
    vault.save_chat_secret(item, &value).unwrap();
    assert!(password(&vault, item).as_deref() == Some(value.as_str()));
    assert!(vault.save_chat_secret(item, &other).is_err());
    assert!(password(&vault, item).as_deref() == Some(value.as_str()));
    assert!(vault.save_chat_secret("providers/other", &value).is_err());
    assert!(vault.save_chat_secret("chat-secrets/empty", "").is_err());
}

#[test]
fn v2_rotates_only_the_api_key_beside_a_v1_sign_in() {
    let (home, server) = (home(), StandIn::start(EMAIL, "fixture"));
    let vault = server.vault(home.path(), "ada");
    let provider = "openai-codex";
    let name = "providers/openai-codex";
    let mut credentials = json!({"oauthAccessToken": "dummy-sign-in", "refreshToken": "dummy-refresh", "expiresAt": 42});
    let record = json!({
        "schemaVersion": 1, "kind": "provider-credential", "provider": provider,
        "credentials": credentials, "config": {}, "updatedAt": "before",
        "provenance": {"source": "auth-flow", "updatedAt": "before"}
    });
    server.put(name, provider, &record.to_string());
    assert!(vault.provider_api_key(provider).unwrap().is_none());
    for key in ["dummy-first", "dummy-replacement"] {
        vault.save_provider_api_key(provider, key).unwrap();
        credentials["apiKey"] = key.into();
        let item = vault.item(name).unwrap().unwrap();
        assert_eq!(item.username, provider);
        let saved: Value = serde_json::from_str(&item.password).unwrap();
        assert_eq!(saved["credentials"], credentials);
        assert_eq!(saved["provenance"]["updatedAt"], saved["updatedAt"]);
        assert_eq!(saved["provenance"]["source"], "manual");
        assert_eq!(
            vault.provider_api_key(provider).unwrap().unwrap().as_str(),
            key
        );
    }
}

#[test]
fn api_key_records_are_provider_bound_and_fail_closed_without_echoing_values() {
    let (home, server) = (home(), StandIn::start(EMAIL, "fixture"));
    let vault = server.vault(home.path(), "ada");
    let record = |provider: &str| {
        json!({
            "schemaVersion": 1, "kind": "provider-credential", "provider": provider,
            "credentials": {"apiKey": "dummy-private"}, "config": {}
        })
    };
    let mut proxy = record("anthropic");
    proxy["config"]["baseUrl"] = json!("https://dummy-private.invalid");
    let mut future = record("openai-compat");
    future["schemaVersion"] = json!(2);
    server.put("providers/anthropic", "", &proxy.to_string());
    server.put("providers/openai-compat", "", &future.to_string());
    server.put("providers/minimax", "", &record("openai").to_string());
    server.put("providers/openai", "", "dummy-private");
    for _ in 0..2 {
        server.put(
            "providers/openai-codex",
            "",
            &record("openai-codex").to_string(),
        );
    }
    for provider in [
        "anthropic",
        "openai-compat",
        "minimax",
        "openai",
        "openai-codex",
        "../other",
    ] {
        let read = vault.provider_api_key(provider).unwrap_err();
        let save = vault
            .save_provider_api_key(provider, "dummy-private")
            .unwrap_err();
        assert!(!format!("{read} {save}").contains("dummy-private"));
    }
    assert!(vault.save_provider_api_key("minimax", "  ").is_err());
    assert_eq!(server.asked("/api/ciphers"), 0);
}

#[test]
fn a_copilot_save_keeps_pool_fields_and_refuses_an_ambiguous_record() {
    let (home, server) = (home(), StandIn::start(EMAIL, "fixture"));
    let vault = server.vault(home.path(), "ada");
    let record = json!({
        "schemaVersion": 1, "kind": "provider-credential", "provider": "github-copilot",
        "credentials": {"githubToken": "old", "accountPool": "dummy-pool", "fleetGistToken": "dummy-fleet"},
        "config": {"baseUrl": "https://old.invalid", "fleetMachine": "fixture"}
    });
    server.put(COPILOT, "github-copilot", &record.to_string());
    vault.save_copilot_credential(COPILOT, "new").unwrap();
    let kept: Value = serde_json::from_str(&password(&vault, COPILOT).unwrap()).unwrap();
    assert_eq!(kept["credentials"]["githubToken"], "new");
    assert_eq!(kept["credentials"]["accountPool"], "dummy-pool");
    assert_eq!(kept["credentials"]["fleetGistToken"], "dummy-fleet");
    assert_eq!(kept["config"], json!({"fleetMachine": "fixture"}));
    server.put(COPILOT, "github-copilot", &record.to_string());
    assert!(vault.save_copilot_credential(COPILOT, "another").is_err());
    assert_eq!(server.asked("/api/ciphers"), 1);
}

#[test]
fn a_copilot_credential_is_saved_in_ouros_record_and_replaced_in_place() {
    let (home, server) = (home(), StandIn::start(EMAIL, "one"));
    let vault = server.vault(home.path(), "ada");
    assert!(vault.copilot_credential(COPILOT).unwrap().is_none());
    vault
        .save_copilot_credential(COPILOT, "ghu_first\n")
        .unwrap();
    assert_eq!(
        **vault.copilot_credential(COPILOT).unwrap().unwrap(),
        *r#"{"githubToken":"ghu_first"}"#
    );
    vault
        .save_copilot_credential(
            COPILOT,
            r#"{"token":"ghu_second","base_url":"https://x.example"}"#,
        )
        .unwrap();
    let read: Value =
        serde_json::from_str(&vault.copilot_credential(COPILOT).unwrap().unwrap()).unwrap();
    assert_eq!(
        read,
        json!({"githubToken": "ghu_second", "baseUrl": "https://x.example"})
    );
    let record = password(&vault, "providers/github-copilot").unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["schemaVersion"], 1);
    assert_eq!(record["credentials"], json!({"githubToken": "ghu_second"}));
    assert_eq!(record["updatedAt"], record["provenance"]["updatedAt"]);
    assert_eq!(
        server.account().sync["ciphers"].as_array().unwrap().len(),
        1
    );

    for (text, why) in [
        (r#"{"token":"t","refresh":"r"}"#, "not refresh"),
        (r#"{"base_url":"https://x"}"#, "has no token"),
        ("{", "not readable JSON"),
    ] {
        let said = vault
            .save_copilot_credential(COPILOT, text)
            .unwrap_err()
            .to_string();
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn a_second_copilot_credential_has_its_own_item_and_keeps_its_integration_id() {
    let (home, server) = (home(), StandIn::start(EMAIL, "two"));
    let vault = server.vault(home.path(), "ada");
    let second = "providers/github-copilot-second";
    let with_id = r#"{"token":"ghu_second","integration_id":"some-app"}"#;
    vault.save_copilot_credential(COPILOT, "gho_first").unwrap();
    let first = password(&vault, COPILOT);
    vault.save_copilot_credential(second, with_id).unwrap();
    let read = vault.copilot_credential(second).unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&read).unwrap(),
        json!({"githubToken": "ghu_second", "integrationId": "some-app"})
    );
    // `ouro` reads the first, so that one's record takes nothing new.
    assert!(vault.save_copilot_credential(COPILOT, with_id).is_err());

    let refusal = json!({"message": "not now"});
    server.account().instead = vec![("/api/ciphers/", 500, refusal)];
    assert!(vault.remove(second).is_err());
    server.account().instead.clear();
    vault.remove(second).unwrap();
    assert!(vault.copilot_credential(second).unwrap().is_none());
    assert_eq!(password(&vault, COPILOT), first);
}

#[test]
fn a_copilot_record_that_is_wrong_or_there_twice_is_not_used() {
    for (records, why) in [
        (
            vec![r#"{"kind":"provider-credential","provider":"minimax"}"#],
            "not one ouro wrote",
        ),
        (vec!["ghu_bare"], "not one ouro wrote"),
        (vec!["{}", "{}"], "more than one"),
    ] {
        let (home, server) = (home(), StandIn::start(EMAIL, why));
        for record in records {
            server.put("providers/github-copilot", "", record);
        }
        let vault = server.vault(home.path(), "ada");
        let said = vault.copilot_credential(COPILOT).unwrap_err().to_string();
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn an_item_changed_elsewhere_since_it_was_read_is_not_overwritten() {
    let (home, server) = (home(), StandIn::start(EMAIL, "changed"));
    let vault = server.vault(home.path(), "ada");
    vault.save_copilot_credential(COPILOT, "ghu_first").unwrap();
    let refusal = json!({"message": "The cipher you are updating is out of date."});
    server.account().instead = vec![("/api/ciphers/", 400, refusal)];
    let said = vault
        .save_copilot_credential(COPILOT, "ghu_second")
        .unwrap_err();
    assert!(said.to_string().contains("HTTP 400"), "{said}");
    let kept = vault.copilot_credential(COPILOT).unwrap().unwrap();
    assert!(kept.contains("ghu_first"));
}

#[test]
fn only_the_dead_copilot_token_is_replaced_and_none_is_made() {
    let (home, server) = (home(), StandIn::start(EMAIL, "dead"));
    let vault = server.vault(home.path(), "ada");
    let replace = |dead| vault.replace_copilot_credential(COPILOT, dead, "gho_working");
    assert!(!replace("gho_dead").unwrap());
    assert!(password(&vault, COPILOT).is_none());
    vault.save_copilot_credential(COPILOT, "gho_newer").unwrap();
    let newer = password(&vault, COPILOT);
    assert!(!replace("gho_dead").unwrap());
    assert_eq!(password(&vault, COPILOT), newer);
    assert!(replace("gho_newer").unwrap());
    assert!(password(&vault, COPILOT).unwrap().contains("gho_working"));
}

#[test]
fn the_copies_key_is_the_vaults_then_this_machines_then_a_new_one() {
    let (home, server) = (home(), StandIn::start(EMAIL, "copies"));
    let vault = server.vault(home.path(), "ada");
    let here = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
    assert_eq!(
        **vault.copies_key(Some(&format!("{here}\n"))).unwrap(),
        *here
    );
    assert_eq!(
        password(&vault, "runtime/copies-key").as_deref(),
        Some(here)
    );
    let other = "ICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICA=";
    assert_eq!(**vault.copies_key(Some(other)).unwrap(), *here);

    let fresh = StandIn::start(EMAIL, "copies");
    let vault = fresh.vault(home.path(), "ada");
    let made = vault.copies_key(Some("not a key")).unwrap();
    assert!(copies_key_is_valid(&made));
    assert_eq!(vault.copies_key(None).unwrap(), made);

    let damaged = StandIn::start(EMAIL, "copies");
    damaged.put("runtime/copies-key", "", "damaged");
    let vault = damaged.vault(home.path(), "ada");
    let said = vault.copies_key(Some(here)).unwrap_err().to_string();
    assert!(said.contains("is not a key"), "{said}");
}

#[test]
fn an_item_that_cannot_be_read_is_never_taken_for_none() {
    let (home, server) = (home(), StandIn::start(EMAIL, "unreadable"));
    server.put("runtime/copies-key", "", "x");
    let elsewhere = StandIn::holding(&written_by_ouro());
    let foreign = elsewhere.account().sync["ciphers"][0]["name"].clone();
    server.account().sync["ciphers"][0]["name"] = foreign;
    let vault = server.vault(home.path(), "ada");
    let said = vault.copies_key(None).unwrap_err().to_string();
    assert!(
        said.contains("whether it has runtime/copies-key is unknown"),
        "{said}"
    );
    assert_eq!(server.asked("/api/ciphers"), 0);
}

#[test]
fn an_a2a_key_comes_back_for_its_own_identity_only() {
    let (home, server) = (home(), StandIn::start(EMAIL, "a2a"));
    let vault = server.vault(home.path(), "ada");
    let did = "did:key:z6MkfirstKey";
    assert!(vault.a2a_seed(did).unwrap().is_none());
    vault.save_a2a_seed(did, &[7; 32]).unwrap();
    assert_eq!(**vault.a2a_seed(did).unwrap().unwrap(), [7; 32]);
    let writes = server.asked("/api/ciphers");
    vault.save_a2a_seed(did, &[7; 32]).unwrap();
    assert_eq!(server.asked("/api/ciphers"), writes, "already kept");
    assert!(vault.a2a_seed("did:key:z6Mkother").unwrap().is_none());
    assert!(vault.a2a_seed("did:web:x").is_err());
}

#[test]
fn a_channel_is_kept_once_and_only_replaced_when_it_may_be() {
    let (home, server) = (home(), StandIn::start(EMAIL, "channels"));
    let vault = server.vault(home.path(), "ada");
    assert!(vault.channel("telegram").unwrap().is_none());
    let any = |_: &str| true;
    vault.save_channel("telegram", "first", &any).unwrap();
    vault.save_channel("telegram", "second", &any).unwrap();
    vault.save_channel("mail", "other", &any).unwrap();
    let only_first = |now: &str| now == "first";
    vault
        .save_channel("telegram", "third", &only_first)
        .unwrap();
    let kept = vault.channel("telegram").unwrap().unwrap();
    assert_eq!(kept.as_str(), "second");
}

#[test]
fn a_refused_unlock_is_sent_once_and_a_person_is_told_the_fix() {
    let (home, server) = (home(), StandIn::start(EMAIL, "right"));
    server.account().password = "wrong".into();
    let vault = server.vault(home.path(), "ada");
    for _ in 0..2 {
        let said = vault.item("x").unwrap_err();
        assert_eq!(said.kind, VaultErrorKind::WrongSecret);
        let said = said.to_string();
        assert!(said.contains("`ouro vault unlock --agent ada`"), "{said}");
        assert!(!said.contains("You sent secrets"), "{said}");
    }
    assert_eq!(server.asked("/connect/token"), 1);
}

#[test]
fn a_machine_without_an_unlock_says_who_opens_the_vault() {
    let home = home();
    let unlocks = Unlocks::in_one_store(home.path().into(), StoreKind::PlaintextFile);
    let vault = AgentVault::at(
        unlocks,
        Address::new("ada", Some("http://127.0.0.1:9"), EMAIL),
    );
    let said = vault.item("x").unwrap_err();
    assert_eq!(said.kind, VaultErrorKind::Locked);
    assert!(
        said.to_string().contains("ouro vault unlock --agent ada"),
        "{said}"
    );
}

#[test]
fn a_token_the_server_ended_is_replaced_and_a_passing_failure_asked_again() {
    let (home, server) = (home(), StandIn::start(EMAIL, "ended"));
    server.put("x", "", "1");
    let vault = server.vault(home.path(), "ada");
    assert_eq!(password(&vault, "x").as_deref(), Some("1"));
    server.account().end_sessions();
    assert_eq!(password(&vault, "x").as_deref(), Some("1"));
    assert_eq!(server.asked("/connect/token"), 2);
    server.account().instead = vec![("/api/sync", 503, Value::Null)];
    assert_eq!(password(&vault, "x").as_deref(), Some("1"));
}

#[test]
fn an_account_v2_cannot_open_says_so() {
    let (home, server) = (home(), StandIn::start(EMAIL, "argon"));
    server.account().kdf = 1;
    let said = server.vault(home.path(), "ada").item("x").unwrap_err();
    assert_eq!(said.kind, VaultErrorKind::Unsupported);
}

#[test]
fn a_slow_vault_is_left_when_time_is_up() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let (home, server) = (home(), StandIn::start(EMAIL, "slow"));
    let saved = server.vault(home.path(), "ada");
    assert_eq!(saved.agent(), "ada");
    let file = home.path().join("x");
    let unlocks = Unlocks::in_one_store(file, StoreKind::PlaintextFile);
    let at = Address::new("ada", Some(&url), EMAIL);
    unlocks.save(&at, "slow").unwrap();
    let vault = AgentVault::at(unlocks, at);
    let said = vault.within(Duration::from_millis(50), |v| v.item("x"));
    assert!(
        said.unwrap_err()
            .to_string()
            .contains("did not answer in time")
    );
}

#[test]
fn a_save_nobody_waits_for_any_more_writes_nothing() {
    let (home, server) = (home(), StandIn::start(EMAIL, "too late"));
    let vault = server.vault(home.path(), "ada");
    // The server answers nothing while its account is held.
    let held = server.account();
    let saved = vault.within(Duration::from_millis(200), |v| {
        v.save_copilot_credential(COPILOT, "ghu_late")
    });
    assert!(saved.unwrap_err().to_string().contains("in time"));
    drop(held);
    for _ in 0..200 {
        if server.asked("/api/sync") > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // This waits its turn behind the save.
    assert!(vault.copilot_credential(COPILOT).unwrap().is_none());
    assert_eq!(server.asked("/api/ciphers"), 0);
}

#[test]
fn shared_logins_are_listed_without_passwords_and_found_by_name_or_host() {
    let home = home();
    let (_own, _bitwarden, vault) = sharing(home.path());
    let said = vault.shared_login(" ").unwrap();
    assert!(
        !said.contains("gh-pass") && !said.contains("npm-pass"),
        "{said}"
    );
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["account"], "Ada@Example.com");
    assert_eq!(said["organizations"][0]["name"], "Family");
    assert_eq!(
        said["organizations"][0]["people"],
        json!([
            {"email": "ada@example.com", "name": "Ada", "membership": "confirmed"},
            {"email": "new@example.com", "membership": "invited"},
        ])
    );
    assert_eq!(
        said["items"][0],
        json!({"name": "GitHub", "kind": "login", "hosts": ["github.com"], "username": "octo"})
    );
    assert_eq!(said["items"].as_array().unwrap().len(), 7, "not its own");

    for asked in ["NPM", "npmjs.com", "https://registry.npmjs.com/login"] {
        let said: Value = serde_json::from_str(&vault.shared_login(asked).unwrap()).unwrap();
        assert_eq!(said["password"], "npm-pass", "{asked}");
    }
    let one: Value = serde_json::from_str(&vault.shared_login("github (octo)").unwrap()).unwrap();
    assert_eq!(
        (&one["password"], &one["notes"]),
        (&json!("gh-pass"), &json!("2fa in app"))
    );

    let said = vault.shared_login("github.com").unwrap_err().to_string();
    assert_eq!(
        said,
        r#"2 shared items match "github.com": "GitHub (octo)", "GitHub (work)". Ask again with one exact name; if two are the same, ask the person to rename one, since only they can sign in to their Bitwarden."#
    );
    let said = vault.shared_login("nothing").unwrap_err().to_string();
    assert!(said.contains(r#"No shared item matches "nothing". Shared with Ada@Example.com: "GitHub" (github.com)"#), "{said}");
}

/// `ouro vault shared-login` is held to the same answers in `src/__tests__/repertoire/shared-logins.test.ts`.
#[test]
fn shared_cards_and_identities_are_answered_as_ouros_own_door_answers() {
    let home = home();
    let (_own, _bitwarden, vault) = sharing(home.path());
    let answers: Value =
        serde_json::from_str(include_str!("fixtures/shared-answers.json")).unwrap();
    for (asked, answer) in answers.as_object().unwrap() {
        match vault.shared_login(asked) {
            Ok(said) => {
                let mut said: Value = serde_json::from_str(&said).unwrap();
                said.as_object_mut().unwrap().remove("organizations");
                assert_eq!(&said, answer, "{asked}");
            }
            Err(said) => assert_eq!(&json!(said.to_string()), answer, "{asked}"),
        }
    }
}

#[test]
fn shared_logins_that_are_not_set_up_say_what_to_save() {
    let (home, server) = (home(), StandIn::start(EMAIL, "no account"));
    let vault = server.vault(home.path(), "ada");
    // With no account to share with, nothing is shared, and why.
    let listed: Value = serde_json::from_str(&vault.shared_login(" ").unwrap()).unwrap();
    assert_eq!(listed["items"], json!([]), "{listed}");
    assert_eq!(listed["account"], Value::Null, "{listed}");
    let next = listed["next"].as_str().unwrap();
    assert!(
        next.starts_with("Nobody can share anything with you yet.")
            && next.contains("its vault has no ops/bitwarden/ada or"),
        "{next}"
    );
    let said = vault.shared_login("x").unwrap_err();
    assert_eq!(said.kind, VaultErrorKind::NotSetUp);
    // With half of an account, people may have shared something that can't be read yet.
    for (agent, half) in [("ada", ""), ("bea", "/api-key")] {
        server.put(&format!("ops/bitwarden/{agent}{half}"), "someone", "pw");
        let vault = server.vault(home.path(), agent);
        let said = vault.shared_login("").unwrap_err();
        assert_eq!(said.kind, VaultErrorKind::NotSetUp, "{agent}");
    }
    let said = said.to_string();
    assert!(
        said.contains("its vault has no ops/bitwarden/ada or ops/bitwarden/ada/api-key. Save"),
        "{said}"
    );
}

#[test]
fn an_unlock_is_only_for_the_agent_in_its_own_folder() {
    let home = home();
    let copy = home.path().join("ada.ouro");
    std::fs::create_dir(&copy).unwrap();
    let config = json!({"vault": {"email": EMAIL}}).to_string();
    std::fs::write(copy.join("agent.json"), config).unwrap();
    assert!(AgentVault::of(&copy).is_none());
}
