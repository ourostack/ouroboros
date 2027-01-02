//! `ouro-v2 vault ...`, run as a person or a script runs it: the real program in a made-up home,
//! with no Node program to be found, against a stand-in vault server.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE};
use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, StoreKind, Unlocks};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const EMAIL: &str = "ada@example.invalid";
/// In every value the made-up vault holds, and in nothing else.
const SECRET: &str = "synthetic-value";

struct Fixture {
    home: tempfile::TempDir,
    bundle: PathBuf,
    server: StandIn,
}

struct Ran {
    exit: i32,
    out: String,
    err: String,
}

impl Ran {
    fn lines(&self) -> Vec<&str> {
        assert_eq!(self.exit, EXIT_DONE, "{}{}", self.out, self.err);
        self.out.lines().collect()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }

    fn says(&self, words: &str) {
        let all = format!("{}{}", self.out, self.err);
        assert!(all.contains(words), "{words} in {all}");
        assert!(!all.contains(SECRET), "{all}");
    }

    /// It failed with `code`, and gave no value away.
    fn refused(&self, code: &str) {
        assert_eq!(self.exit, EXIT_ERROR, "{}{}", self.out, self.err);
        assert_eq!(self.json()["error"]["code"], code, "{}", self.out);
        self.says("");
    }
}

/// The login the tests run as, as the system names it.
fn login() -> String {
    let mut ask = if cfg!(windows) {
        Command::new("whoami")
    } else {
        let mut id = Command::new("/usr/bin/id");
        id.arg("-un");
        id
    };
    let said = String::from_utf8(ask.output().unwrap().stdout).unwrap();
    said.trim().rsplit('\\').next().unwrap().to_owned()
}

fn record(fields: Value) -> String {
    json!({"schemaVersion": 1, "updatedAt": "2027-01-02T03:04:05.006Z", "publicFields": {}, "secretFields": fields})
        .to_string()
}

impl Fixture {
    /// An agent with a vault, no unlock for it here, and an owner whose login this is.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = StandIn::start(EMAIL, &format!("{SECRET} {}", home.path().display()));
        let bundle = home.path().join("AgentBundles/ada.ouro");
        std::fs::create_dir_all(bundle.join("friends")).unwrap();
        let fixture = Self {
            home,
            bundle,
            server,
        };
        fixture.configure(json!({"email": EMAIL, "serverUrl": fixture.server.url}));
        fixture.friend("owner", "family", &login());
        fixture
    }

    fn unlocked() -> Self {
        let fixture = Self::new();
        let unlocks =
            Unlocks::in_one_store(fixture.home.path().to_owned(), StoreKind::PlaintextFile);
        let at = Address::new("ada", Some(&fixture.server.url), EMAIL);
        let password = fixture.server.account().password.clone();
        unlocks.save(&at, &password).unwrap();
        fixture
    }

    fn configure(&self, vault: Value) {
        let lane = json!({"provider": "anthropic", "model": "fixture"});
        let config = json!({"name": "ada", "outward": lane, "inner": lane, "vault": vault});
        std::fs::write(self.bundle.join("agent.json"), config.to_string()).unwrap();
        let meta = json!({"engine": "rust-v2"}).to_string();
        std::fs::write(self.bundle.join("bundle-meta.json"), meta).unwrap();
    }

    fn friend(&self, id: &str, trust: &str, login: &str) {
        let friend = json!({
            "id": id, "name": id, "trustLevel": trust,
            "externalIds": [{"provider": "local", "externalId": login, "linkedAt": "2027-01-02"}],
        });
        let file = self.bundle.join(format!("friends/{id}.json"));
        std::fs::write(file, friend.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        let system = match std::env::var("SystemRoot") {
            Ok(root) => format!("{root}\\System32"),
            Err(_) => "/usr/bin:/bin".into(),
        };
        command
            .args(args)
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("LOCALAPPDATA", self.home.path().join("local"))
            .env("PATH", system)
            .env("OURO_VAULT_UNLOCK_STORE", "plaintext-file")
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null());
        command
    }

    fn vault(&self, args: &[&str]) -> Ran {
        let args = [&["vault"], args, &["--agent", "ada"]].concat();
        let out = self.command(&args).output().unwrap();
        Ran {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }
}

#[test]
fn status_says_whether_this_machine_can_open_the_vault_and_what_it_holds() {
    let fixture = Fixture::new();
    let locked = fixture.vault(&["status"]);
    let at = format!("vault: {EMAIL} at {}", fixture.server.url);
    let first = [
        "agent: ada",
        &at,
        "vault locator: agent.json",
        "local unlock store: plaintext-file (explicit plaintext fallback)",
    ];
    assert_eq!(locked.lines()[..4], first);
    assert_eq!(locked.lines()[4], "local unlock: missing");
    locked.says("vault unlock --agent ada");
    assert_eq!(fixture.server.asked(""), 0, "a locked vault asks nothing");

    let fixture = Fixture::unlocked();
    let empty = fixture.vault(&["status"]);
    assert_eq!(empty.lines()[4], "local unlock: available");
    empty.says("runtime credentials: none stored");
    empty.says("provider credentials: none stored");

    let credential = json!({
        "schemaVersion": 1, "kind": "provider-credential", "provider": "azure",
        "credentials": {"apiKey": SECRET}, "config": {"endpoint": SECRET, "deployment": "d"},
    });
    fixture
        .server
        .put("providers/azure", "azure", &credential.to_string());
    fixture
        .server
        .put("providers/minimax", "minimax", &format!("{{{SECRET}"));
    let config = json!({
        "schemaVersion": 1, "kind": "runtime-config", "updatedAt": "2027-01-02T03:04:05.006Z",
        "config": {"voice": {"token": SECRET, "on": true}, "apiKey": SECRET},
    });
    fixture
        .server
        .put("runtime/config", "", &config.to_string());
    let full = fixture.vault(&["status", "--store", "plaintext-file"]);
    full.says("runtime credentials: apiKey, voice.on, voice.token (runtime_");
    full.says("  azure: credential fields apiKey, config fields deployment, endpoint");
    full.says("  minimax: not a provider credential ouro wrote");
    let data = fixture.vault(&["status", "--json"]).json()["data"].clone();
    assert_eq!(data["unlocked"], true);
    assert_eq!(data["providers"][0]["credentialFields"], json!(["apiKey"]));
    assert!(!data.to_string().contains(SECRET), "{data}");
}

#[test]
fn an_agent_with_no_vault_and_a_copy_elsewhere_say_so() {
    let fixture = Fixture::new();
    fixture.configure(Value::Null);
    let none = fixture.vault(&["status"]);
    assert_eq!(
        none.lines()[1..3],
        [
            "vault: ada@ouro.bot at https://vault.ouro.bot",
            "vault locator: not configured in agent.json"
        ]
    );
    none.says("vault create --agent ada");
    fixture
        .vault(&["item", "list", "--json"])
        .refused("vault_not_configured");

    fixture.configure(json!({"email": EMAIL, "serverUrl": fixture.server.url}));
    let copy = fixture.home.path().join("copy/ada.ouro");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::copy(fixture.bundle.join("agent.json"), copy.join("agent.json")).unwrap();
    let args = ["vault", "status", "--json", "--bundle"];
    let out = fixture.command(&args).arg(&copy).output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.contains("vault_elsewhere"), "{said}");
}

#[test]
fn items_are_listed_and_looked_at_without_their_values() {
    let fixture = Fixture::unlocked();
    let none = fixture.vault(&["item", "list"]);
    assert_eq!(
        none.lines(),
        [
            "agent: ada",
            "items: none stored",
            "secret values were not printed"
        ]
    );
    for name in ["travel/hotel", "travel/airline", "travels", "runtime/x"] {
        fixture.server.put(name, "ada@air.invalid", SECRET);
    }
    let all = fixture.vault(&["item", "list"]);
    assert_eq!(
        all.lines()[1],
        "items: runtime/x, travel/airline, travel/hotel, travels"
    );
    for prefix in ["travel", "travel/"] {
        let some = fixture.vault(&["item", "list", "--prefix", prefix]);
        assert_eq!(some.lines()[1], format!("prefix: {prefix}"));
        assert_eq!(some.lines()[2], "items: travel/airline, travel/hotel");
        some.says("");
    }
    let wrong = fixture.vault(&["item", "list", "--prefix", "/travel"]);
    assert_eq!(wrong.exit, EXIT_USAGE);

    let there = fixture.vault(&["item", "status", "--item", "travel/airline"]);
    assert_eq!(
        there.lines()[1..5],
        [
            "item: vault:ada:travel/airline",
            "status: present",
            "username: ada@air.invalid",
            "secret values were not printed"
        ]
    );
    there.says("ouro-v2 vault item get --agent ada --item travel/airline | your-command");
    let managed = fixture.vault(&["item", "status", "--item", "runtime/x"]);
    assert!(!managed.out.contains("item get"), "{}", managed.out);
    let missing = fixture.vault(&["item", "status", "--item", "nope"]);
    assert_eq!(missing.lines()[2], "status: missing");
    for item in ["/nope", "a\tb", " "] {
        let wrong = fixture.vault(&["item", "status", "--item", item]);
        assert_eq!(wrong.exit, EXIT_USAGE, "{item:?}");
    }

    // One it can't open may be the one asked for, so it doesn't say there is none.
    fixture.server.account().sync["ciphers"][0]["name"] = json!("2.AAAA|AAAA|AAAA");
    fixture
        .vault(&["item", "list"])
        .says("1 more items are in the vault and can't be decrypted");
    fixture
        .vault(&["item", "status", "--item", "travel/hotel", "--json"])
        .refused("vault_read_failed");
}

#[test]
fn a_locked_or_refusing_vault_is_a_failure_a_person_can_act_on() {
    let locked = Fixture::new();
    locked
        .vault(&["item", "list", "--json"])
        .refused("vault_locked");
    let fixture = Fixture::unlocked();
    fixture.server.account().login_hash = "another".into();
    let refused = fixture.vault(&["item", "list", "--json"]);
    refused.refused("vault_locked");
    assert_eq!(
        refused.json()["error"]["repair"]["actor"],
        "human-required",
        "{}",
        refused.out
    );
    fixture
        .vault(&["status"])
        .says("runtime credentials: unavailable (");
}

#[test]
fn runtime_settings_are_named_for_the_agent_and_for_this_machine() {
    let fixture = Fixture::unlocked();
    let none = fixture.vault(&["config", "status"]);
    assert_eq!(
        none.lines()[..3],
        [
            "agent: ada",
            "agent runtime config item: vault:ada:runtime/config",
            "status: none stored"
        ]
    );
    none.says("ada runs on ouro-v2. ouro-v2 and its senses don't read this");

    let machine = fixture.vault(&["config", "status", "--scope", "machine", "--json"]);
    let item = machine.json()["data"]["machine"]["item"].clone();
    let item = item.as_str().unwrap();
    assert!(item.starts_with("runtime/machines/machine_"), "{item}");
    let config = json!({
        "schemaVersion": 1, "kind": "runtime-config", "updatedAt": "2027-01-02T03:04:05.006Z",
        "config": {"bluebubbles": {"password": SECRET}},
    });
    fixture.server.put(item, item, &config.to_string());
    fixture
        .server
        .put("runtime/config", "", &format!("[\"{SECRET}\"]"));
    let all = fixture.vault(&["config", "status", "--scope", "all"]);
    all.says("error: runtime credential payload must be an object");
    all.says(&format!("machine runtime config item: vault:ada:{item}"));
    all.says("fields: bluebubbles.password");
}

/// `ouro-v2 vault item get` with its output in a pipe.
fn got(fixture: &Fixture, args: &[&str]) -> Ran {
    fixture.vault(&[&["item", "get", "--item"], args].concat())
}

#[test]
fn get_pipes_exactly_what_was_saved() {
    let fixture = Fixture::unlocked();
    let plain = format!(" {SECRET}\n\u{2603}\n");
    fixture.server.put("plain", "", &plain);
    fixture.server.put("number", "", "42");
    fixture
        .server
        .put("one", "", &record(json!({"pin": SECRET})));
    fixture
        .server
        .put("two", "", &record(json!({"a": "first", "b": "second"})));
    for (args, value) in [
        (&["plain"][..], plain.as_str()),
        (&["plain", "--secret-field", "password"], &plain),
        (&["number"], "42"),
        (&["one"], SECRET),
        (&["one", "--secret-field", "pin"], SECRET),
        (&["two", "--secret-field", "b"], "second"),
    ] {
        let ran = got(&fixture, args);
        assert_eq!(
            (ran.exit, &*ran.out, &*ran.err),
            (EXIT_DONE, value, ""),
            "{args:?}"
        );
    }
    fixture.server.put("odd", "", &format!("[\"{SECRET}\"]"));
    for (args, code) in [
        (
            &["plain", "--secret-field", "pin", "--json"][..],
            "vault_item_field",
        ),
        (&["two", "--json"], "vault_item_field"),
        (
            &["two", "--secret-field", "c", "--json"],
            "vault_item_field",
        ),
        (&["odd", "--json"], "vault_item_format"),
        (&["nope", "--json"], "vault_item_missing"),
    ] {
        got(&fixture, args).refused(code);
    }
}

#[test]
fn get_gives_nothing_to_a_file_for_a_managed_item_or_to_another_login() {
    let fixture = Fixture::unlocked();
    fixture.server.put("plain", "", SECRET);
    fixture.server.put("providers/anthropic", "", SECRET);

    let file = fixture.home.path().join("out");
    let args = ["vault", "item", "get", "--item", "plain", "--agent", "ada"];
    let out = fixture
        .command(&args)
        .stdout(std::fs::File::create(&file).unwrap())
        .output()
        .unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(EXIT_ERROR));
    assert!(said.contains("never to a terminal or file"), "{said}");
    assert_eq!(std::fs::read(&file).unwrap(), b"");

    got(&fixture, &["providers/anthropic", "--json"]).refused("vault_item_denied");
    let unnamed = ["vault", "item", "get", "--item", "plain"];
    let unnamed = fixture.command(&unnamed).output().unwrap();
    assert_eq!(unnamed.status.code(), Some(EXIT_USAGE));

    fixture.friend("other", "family", &format!("{}@laptop", login()));
    let two = got(&fixture, &["plain", "--json"]);
    two.refused("vault_item_denied");
    two.says("2 active family records");
    std::fs::remove_file(fixture.bundle.join("friends/other.json")).unwrap();
    fixture.friend("owner", "friend", &login());
    let demoted = got(&fixture, &["plain", "--json"]);
    demoted.refused("vault_item_denied");
    demoted.says("aren't an active family person's");
    fixture.friend("owner", "stranger", "somebody-else");
    got(&fixture, &["plain", "--json"]).refused("vault_item_denied");
    std::fs::write(fixture.bundle.join("friends/torn.json"), "{").unwrap();
    got(&fixture, &["plain", "--json"]).refused("vault_item_denied");
    assert_eq!(fixture.server.asked(""), 0, "denied before the vault");
}

/// The agent's own login has no friend record: it is the one the bundle belongs to.
#[cfg(unix)]
#[test]
fn get_serves_the_agents_own_login_whatever_it_is_called() {
    let fixture = Fixture::unlocked();
    fixture.server.put("plain", "", SECRET);
    fixture.friend("owner", "family", "somebody-else");
    let ran = got(&fixture, &["plain"]);
    assert_eq!((ran.exit, &*ran.out), (EXIT_DONE, SECRET), "{}", ran.err);
    let friends = fixture.bundle.join("friends");
    let moved = fixture.home.path().join("friends");
    std::fs::rename(&friends, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, Path::new(&friends)).unwrap();
    got(&fixture, &["plain", "--json"]).refused("vault_item_denied");
}
