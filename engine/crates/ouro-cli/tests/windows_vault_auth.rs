//! `ouro-v2.exe auth` on Windows with a vault behind it: the real program, throwaway user and
//! credential folders, the credential store a Windows user gets and a stand-in vault server. Each
//! command is a process of its own, so nothing is remembered between them.

use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, StoreKind, Unlocks};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const EMAIL: &str = "fixture@example.invalid";

struct Fixture {
    home: tempfile::TempDir,
    bundle: PathBuf,
    server: StandIn,
}

struct Answer {
    code: Option<i32>,
    json: Value,
    all: String,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = StandIn::start(EMAIL, "stand-in");
        let bundle = home.path().join("AgentBundles").join("ada.ouro");
        std::fs::create_dir_all(&bundle).unwrap();
        let lane = json!({"provider": "anthropic", "model": "fixture"});
        let config = json!({
            "name": "ada", "outward": lane, "inner": lane,
            "vault": {"email": EMAIL, "serverUrl": server.url},
        });
        std::fs::write(bundle.join("agent.json"), config.to_string()).unwrap();
        // In the made-up home, where losing the credential folder leaves it alone.
        Unlocks::in_one_store(home.path().to_owned(), StoreKind::PlaintextFile)
            .save(&Address::new("ada", Some(&server.url), EMAIL), "stand-in")
            .unwrap();
        Self {
            home,
            bundle,
            server,
        }
    }

    fn auth(&self, provider: &str, args: &[&str], stdin: &str) -> Answer {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["auth", "--provider", provider, "--json", "--bundle"])
            .arg(&self.bundle)
            .args(args)
            .env("USERPROFILE", self.home.path())
            .env("HOME", self.home.path())
            .env("LOCALAPPDATA", self.home.path().join("local"))
            .env_remove("OURO_VAULT_UNLOCK_STORE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads no input may end first.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        Answer {
            code: out.status.code(),
            json: serde_json::from_str(&stdout).unwrap_or(Value::Null),
            all: format!("{stdout}{}", String::from_utf8_lossy(&out.stderr)),
        }
    }
}

/// Every file under `dir` that holds `text`.
fn holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(holding(&path, text));
        } else if let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(text.len()).any(|w| w == text.as_bytes())
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_lost_credential_comes_back_from_the_vault_in_the_next_process() {
    let fixture = Fixture::new();
    for provider in ["anthropic", "openai-codex", "minimax", "github-copilot"] {
        let value = format!("dummy-{provider}-value");
        let missing = fixture.auth(provider, &["--check"], "");
        assert!(
            !missing.all.contains("\"configured\":true"),
            "{}",
            missing.all
        );

        let saved = fixture.auth(provider, &["--credential-stdin"], &value);
        assert_eq!(saved.code, Some(0), "{}", saved.all);
        assert_eq!(saved.json["data"]["source"], "keychain", "{}", saved.all);
        assert_eq!(saved.json["data"]["vault"], "saved", "{}", saved.all);
        let files = holding(fixture.home.path(), &value);
        assert!(files.is_empty(), "readable on disk: {files:?}");

        // This computer loses its copy. One process takes the vault's, and the next has its own.
        std::fs::remove_dir_all(fixture.home.path().join("local")).unwrap();
        let found = fixture.auth(provider, &["--check"], "");
        assert_eq!(found.json["data"]["source"], "vault", "{}", found.all);
        let kept = fixture.auth(provider, &["--check"], "");
        assert_eq!(kept.json["data"]["source"], "keychain", "{}", kept.all);

        let taken = fixture.auth(provider, &["--from-vault"], "");
        assert_eq!(taken.code, Some(0), "{}", taken.all);
        let refused = fixture.auth(provider, &["--delete"], "");
        assert_ne!(refused.code, Some(0), "{}", refused.all);
        for answer in [missing, saved, found, kept, taken, refused] {
            assert!(!answer.all.contains(&value), "{provider}'s value was shown");
        }
        let files = holding(fixture.home.path(), &value);
        assert!(files.is_empty(), "readable on disk: {files:?}");
    }
}

#[test]
fn a_save_the_vault_refuses_or_cannot_confirm_is_said_and_kept_here() {
    for (status, why) in [(403, "HTTP 403"), (200, "back")] {
        let fixture = Fixture::new();
        // The server's own answer repeats the value, as a careless one might.
        fixture.server.account().instead = vec![(
            "/api/ciphers",
            status,
            json!({"message": "dummy-refused-value"}),
        )];
        let saved = fixture.auth("anthropic", &["--credential-stdin"], "dummy-refused-value");
        assert_eq!(saved.code, Some(0), "{}", saved.all);
        assert_eq!(saved.json["data"]["vault"], "not-saved", "{}", saved.all);
        assert!(saved.all.contains(why), "{}", saved.all);
        assert!(!saved.all.contains("dummy-refused-value"));
        assert!(holding(fixture.home.path(), "dummy-refused-value").is_empty());
        let kept = fixture.auth("anthropic", &["--check"], "");
        assert_eq!(kept.json["data"]["source"], "keychain", "{}", kept.all);
    }
}
