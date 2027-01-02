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

impl Fixture {
    /// Runs a command with `input` piped in.
    fn piped(&self, args: &[&str], input: &str) -> Ran {
        use std::io::Write;
        let args = [&["vault"], args, &["--agent", "ada"]].concat();
        let mut child = self
            .command(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // One that refuses its arguments may end before it reads.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        Ran {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// What the vault holds at `item`.
    fn held(&self, item: &str) -> Value {
        let unlocks = Unlocks::in_one_store(self.home.path().to_owned(), StoreKind::PlaintextFile);
        let vault =
            ouro_vault::AgentVault::at(unlocks, Address::new("ada", Some(&self.server.url), EMAIL));
        let found = vault.item(item).unwrap().unwrap();
        serde_json::from_str(&found.password).unwrap()
    }
}

#[test]
fn item_set_saves_a_piped_secret_exactly_and_replaces_the_item() {
    let fixture = Fixture::unlocked();
    let set = |more: &[&str], input: &str| {
        let args = [&["item", "set", "--item", "travel/hotel"], more].concat();
        fixture.piped(&args, input)
    };
    let value = format!(" {SECRET}\nline two ");
    let first = [
        "--secret-field",
        "pin",
        "--secret-stdin",
        "--public-field",
        "url=https://h.invalid/?a=b",
        "--public-field=city=Oslo",
        "--note",
        "for the trip",
    ];
    let saved = set(&first, &format!("{value}\n"));
    assert_eq!(
        saved.lines(),
        [
            "stored ordinary vault item for ada",
            "item: vault:ada:travel/hotel",
            "public fields: city, url",
            "secret fields: pin",
            "notes: present",
            "secret values were not printed"
        ]
    );
    let held = fixture.held("travel/hotel");
    assert_eq!(held["secretFields"], json!({"pin": value}));
    assert_eq!(
        held["publicFields"],
        json!({"city": "Oslo", "url": "https://h.invalid/?a=b"})
    );
    assert_eq!(got(&fixture, &["travel/hotel"]).out, value);

    // The website a person gave it stays; everything else is the new item's.
    fixture.server.put("other", "", "x");
    let theirs = {
        let account = fixture.server.account();
        account.sync["ciphers"][1]["name"].clone()
    };
    fixture.server.account().sync["ciphers"][0]["login"]["uris"][0]["uri"] = theirs.clone();
    let again = set(&["--secret-field", "pin", "--secret-stdin"], SECRET);
    again.says("notes: absent");
    let held = fixture.held("travel/hotel");
    assert_eq!(
        (&held["publicFields"], &held["secretFields"]["pin"]),
        (&json!({}), &json!(SECRET))
    );
    let ciphers = fixture.server.account().sync["ciphers"].clone();
    assert_eq!(ciphers.as_array().unwrap().len(), 2);
    assert_eq!(ciphers[0]["login"]["uris"][0]["uri"], theirs);
}

#[test]
fn item_set_refuses_what_could_lose_or_show_a_secret() {
    let fixture = Fixture::unlocked();
    let one = ["--secret-field", "pin", "--secret-stdin"];
    let set = |item: &str, more: &[&str], input: &str| {
        let args = [&["item", "set", "--json", "--item", item], more].concat();
        fixture.piped(&args, input)
    };
    for item in [
        "providers/azure",
        "runtime/config",
        "runtime/senses/telegram",
    ] {
        set(item, &one, SECRET).refused("vault_item_reserved");
    }
    for input in ["", " \n"] {
        set("a", &one, input).refused("unusable_input");
    }
    let joined = format!("--secret-stdin={SECRET}");
    for wrong in [
        &["--secret-field", "pin", &joined][..],
        &["--secret-stdin"],
        &[
            "--secret-field",
            "a",
            "--secret-field",
            "b",
            "--secret-stdin",
        ],
        &[
            "--secret-field",
            "a",
            "--public-field",
            "a=b",
            "--secret-stdin",
        ],
        &[
            "--template",
            "porkbun-api",
            "--secret-field",
            "a",
            "--secret-stdin",
        ],
        &["--secret-field", "a", "--item", "b", "--secret-stdin"],
        &["--public-field", "nothing"],
        &["--note", "nothing"],
    ] {
        let ran = set("a", wrong, SECRET);
        assert_eq!(ran.exit, EXIT_USAGE, "{wrong:?}: {}", ran.out);
        ran.says("");
    }
    assert_eq!(fixture.server.asked("/api/ciphers"), 0);
    let locked = Fixture::new();
    let args = [&["item", "set", "--json", "--item", "a"][..], &one].concat();
    locked.piped(&args, SECRET).refused("vault_locked");
    fixture
        .server
        .account()
        .instead
        .push(("/api/ciphers", 500, json!(SECRET)));
    set("a", &one, SECRET).refused("vault_write_failed");
}

#[test]
fn config_set_changes_one_setting_and_keeps_the_rest() {
    let fixture = Fixture::unlocked();
    let plain = [
        "config",
        "set",
        "--key",
        "voice.cliPath",
        "--value",
        "/opt/v",
    ];
    let first = fixture.vault(&plain);
    assert_eq!(
        first.lines()[0],
        "stored voice.cliPath for ada in the agent vault runtime/config item"
    );
    assert!(
        first.lines()[1].starts_with("runtime credentials: runtime_"),
        "{}",
        first.out
    );
    let secret = ["config", "set", "--key", "voice.token", "--value-file"];
    let file = fixture.home.path().join("token");
    std::fs::write(&file, format!("{SECRET}\n")).unwrap();
    let from_file = [&secret[..], &[file.to_str().unwrap()]].concat();
    fixture.vault(&from_file).says("value was not printed");
    let held = fixture.held("runtime/config");
    assert_eq!(held["kind"], "runtime-config");
    assert_eq!(
        held["config"],
        json!({"voice": {"cliPath": "/opt/v", "token": SECRET}})
    );
    let status = fixture.vault(&["config", "status"]);
    status.says("fields: voice.cliPath, voice.token");
    // Saved just now, so both name the same revision.
    let revision = |ran: &Ran| {
        let from = ran.out.find("runtime_").unwrap();
        ran.out[from..from + 24].to_owned()
    };
    let last = fixture.vault(&from_file);
    assert_eq!(
        revision(&last),
        revision(&fixture.vault(&["config", "status"]))
    );

    let here = [&secret[..], &["/dev/stdin", "--scope", "machine"]].concat();
    fixture
        .piped(&here, SECRET)
        .says("this machine's vault runtime config item");
    let item = fixture
        .vault(&["config", "status", "--scope", "machine", "--json"])
        .json()["data"]["machine"]["item"]
        .clone();
    let held = fixture.held(item.as_str().unwrap());
    assert_eq!(held["config"], json!({"voice": {"token": SECRET}}));
}

#[test]
fn config_set_never_loses_another_machines_change_or_overwrites_what_it_cannot_read() {
    let fixture = Fixture::unlocked();
    let set = |key: &str, value: &str| {
        fixture.vault(&["config", "set", "--json", "--key", key, "--value", value])
    };
    assert_eq!(set("voice.a", "1").exit, EXIT_DONE);
    let theirs = json!({"schemaVersion": 1, "kind": "runtime-config", "updatedAt": "later", "config": {"voice": {"b": "2"}}});
    let change = theirs.to_string();
    fixture.server.account().before_save = Some(Box::new(move |account| {
        account.resave(0, &change);
    }));
    set("voice.a", "3").refused("vault_write_failed");
    assert_eq!(fixture.held("runtime/config"), theirs);
    assert_eq!(set("voice.a", "3").exit, EXIT_DONE);
    let both = json!({"voice": {"a": "3", "b": "2"}});
    assert_eq!(fixture.held("runtime/config")["config"], both);

    for key in ["voice", "voice.", "a b.c", "x.constructor", "1.a"] {
        assert_eq!(set(key, "1").exit, EXIT_USAGE, "{key}");
    }
    let typed = set("voice.apiKey", SECRET);
    assert_eq!(typed.exit, EXIT_USAGE);
    typed.says("--value-file /dev/stdin");
    fixture.server.account().resave(0, "{\"odd\": true}");
    set("voice.a", "4").refused("vault_write_failed");
    assert_eq!(fixture.held("runtime/config"), json!({"odd": true}));
}

/// Runs a command at a terminal of its own and answers each question once it is asked. Gives
/// everything that terminal showed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn at_a_terminal(fixture: &Fixture, args: &[&str], answers: &[(&str, &str)]) -> (i32, String) {
    use ouro_core::ouro_cli::shell_word;
    use std::io::{Read, Write};
    let args = [&["vault"], args, &["--agent", "ada"]].concat();
    let asked = fixture.command(&args);
    let program = asked.get_program().to_str().unwrap();
    let mut script = Command::new("script");
    if cfg!(target_os = "macos") {
        script.args(["-q", "/dev/null", program]).args(&args);
    } else {
        let words: Vec<_> = [&[program], &args[..]]
            .concat()
            .iter()
            .map(|word| shell_word(word))
            .collect();
        script.args(["-qec", &words.join(" "), "/dev/null"]);
    }
    for (name, value) in asked.get_envs() {
        match value {
            Some(value) => script.env(name, value),
            None => script.env_remove(name),
        };
    }
    let mut child = script
        .current_dir(fixture.home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut keys = child.stdin.take().unwrap();
    let mut screen = child.stdout.take().unwrap();
    let mut shown = Vec::new();
    for (question, answer) in answers {
        let from = shown.len();
        while !String::from_utf8_lossy(&shown[from..]).contains(question) {
            let mut byte = [0];
            let read = screen.read(&mut byte).unwrap_or(0);
            let so_far = String::from_utf8_lossy(&shown);
            assert_eq!(read, 1, "never asked {question:?}: {so_far}");
            shown.push(byte[0]);
        }
        keys.write_all(answer.as_bytes()).unwrap();
    }
    let _ = screen.read_to_end(&mut shown);
    let exit = child.wait().unwrap().code().unwrap();
    (exit, String::from_utf8(shown).unwrap())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_person_types_each_secret_unseen() {
    let fixture = Fixture::unlocked();
    let set = ["item", "set", "--item", "dns", "--template", "porkbun-api"];
    let answers = [
        (
            "Secret field apiKey for dns: ",
            "typo\u{15}synthetic-value-1\r",
        ),
        (
            "Secret field secretApiKey for dns: ",
            " synthetic-value-2 \r",
        ),
    ];
    let (exit, shown) = at_a_terminal(&fixture, &set, &answers);
    assert_eq!(exit, EXIT_DONE, "{shown}");
    assert!(
        !shown.contains(SECRET) && !shown.contains("typo"),
        "{shown}"
    );
    let fields = json!({"apiKey": "synthetic-value-1", "secretApiKey": "synthetic-value-2"});
    assert_eq!(fixture.held("dns")["secretFields"], fields);

    let key = ["config", "set", "--key", "voice.token"];
    let stopped = [("Value for voice.token: ", "synthetic-value\u{3}")];
    let (exit, shown) = at_a_terminal(&fixture, &key, &stopped);
    assert_eq!(exit, EXIT_ERROR, "{shown}");
    assert!(shown.contains("nothing was saved"), "{shown}");
    assert!(!shown.contains(SECRET), "{shown}");
    let typed = [("Value for voice.token: ", "synthetic-value\r")];
    let (exit, shown) = at_a_terminal(&fixture, &key, &typed);
    assert_eq!(exit, EXIT_DONE, "{shown}");
    assert!(!shown.contains(SECRET), "{shown}");
    let voice = &fixture.held("runtime/config")["config"]["voice"];
    assert_eq!(voice["token"], SECRET);
}

#[cfg(target_os = "linux")]
#[test]
fn with_nobody_at_a_terminal_it_says_how_to_pipe_the_secret() {
    let fixture = Fixture::unlocked();
    for args in [
        &["item", "set", "--item", "a", "--secret-field", "pin"][..],
        &["config", "set", "--key", "voice.token"],
    ] {
        let args = [&["vault"], args, &["--agent", "ada", "--json"]].concat();
        let asked = fixture.command(&args);
        // A session of its own has no terminal, whoever runs the tests.
        let mut alone = Command::new("setsid");
        alone
            .arg("-w")
            .arg(asked.get_program())
            .args(asked.get_args());
        for (name, value) in asked.get_envs() {
            match value {
                Some(value) => alone.env(name, value),
                None => alone.env_remove(name),
            };
        }
        let out = alone.stdin(Stdio::null()).output().unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["error"]["code"], "needs_terminal", "{said}");
        let fix = said["error"]["fix"].as_str().unwrap();
        assert!(fix.contains("pipe it in"), "{fix}");
    }
}
