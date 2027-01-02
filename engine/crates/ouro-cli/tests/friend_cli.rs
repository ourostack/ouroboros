//! `ouro-v2 friend list`, `show`, `create`, `update`, `link` and `unlink` over made-up friends, as
//! a program of their own with nothing else on the PATH.

use ouro_cli::ax::validate_outcome;
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_daemon::{
    ControlClient, ControlConfig, ControlServer, Daemon, SyntheticModel, read_descriptor,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "keeper", "outward": lane, "inner": lane, "desk": false});
        home.write("agent.json", &agent.to_string());
        home.write("bundle-meta.json", r#"{"engine": "rust-v2"}"#);
        home.write(".gitignore", "state/\n");
        home.write("psyche/SOUL.md", "Keep promises.");
        home
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("AgentBundles/keeper.ouro")
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.root().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A record as friends writes it, with `more` in it.
    fn friend(&self, id: &str, name: &str, more: Value) {
        let mut record = json!({
            "id": id, "name": name, "kind": "human", "role": "friend", "trustLevel": "friend",
            "recordIncarnation": "0b7e1c52-6a8e-4f0e-9a53-1f4f3d2c1b0a", "recordGeneration": 3,
            "externalIds": [], "notes": {"tea": {"value": "green", "savedAt": "2026-12-01T00:00:00.000Z"}},
            "updatedAt": "2026-12-01T00:00:00.000Z",
        });
        for (key, value) in more.as_object().unwrap() {
            record[key] = value.clone();
        }
        self.write(&format!("friends/{id}.json"), &record.to_string());
    }

    fn record(&self, id: &str) -> Value {
        let file = self.root().join(format!("friends/{id}.json"));
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let home = self.dir.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        (command.env_clear().args(args).current_dir(home))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("TMPDIR", home)
            .env("TEMP", home)
            .env("TMP", home)
            .env("PATH", home);
        #[cfg(windows)]
        if let Some(system) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system);
        }
        command.output().unwrap()
    }

    fn says(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().into()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(&[args, &["--json"]].concat());
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(validate_outcome(&said), Vec::<String>::new(), "{said}");
        said
    }

    /// The code of a refusal, which leaves every friend's file as it was.
    fn refuses(&self, args: &[&str]) -> Value {
        let files = || {
            let mut files: Vec<_> = (std::fs::read_dir(self.root().join("friends")).unwrap())
                .filter_map(|f| f.ok().filter(|f| f.path().is_file()))
                .map(|f| (f.path(), std::fs::read(f.path()).unwrap()))
                .collect();
            files.sort();
            files
        };
        let before = files();
        let said = self.json(args);
        assert_eq!(said["ok"], false, "{said}");
        assert_eq!(files(), before, "{args:?} changed a file");
        said["error"]["code"].clone()
    }
}

fn link<'a>(verb: &'a [&'a str], friend: &'a str, provider: &'a str, id: &'a str) -> Vec<&'a str> {
    let named = ["--friend", friend, "--provider", provider, "--external-id"];
    [verb, &named, &[id]].concat()
}

#[test]
fn a_friend_is_made_listed_shown_changed_and_linked_with_no_node_program() {
    let home = Home::new();
    assert_eq!(home.says(&["friend", "list"]), "no friends found");
    let made = home.says(&["friend", "create", "--name", "Jordan", "--agent", "keeper"]);
    let id = made.strip_prefix("created: ").unwrap();
    let (id, rest) = id.split_once(' ').unwrap();
    assert_eq!(rest, "(Jordan, acquaintance)");
    let listed = home.says(&["friend", "list"]);
    assert_eq!(listed, format!("{id}  Jordan  acquaintance"));

    let changes = [
        "--trust",
        "family",
        "--admission",
        "active",
        "--initiative",
        "proactive",
        "--profile",
        "helper",
    ];
    let said = home.says(&[&["friend", "update", id], &changes[..]].concat());
    assert_eq!(
        said,
        format!(
            "updated: {id} → trust=family, admission=active, initiative=proactive, profile=helper"
        )
    );
    let mail = |verb: &[&str]| home.says(&link(verb, id, "email-address", "jordan@example.com"));
    let linked = format!("linked email-address:jordan@example.com to {id}");
    assert_eq!(mail(&["friend", "link", "keeper"]), linked);
    let already = "identity already linked: email-address:jordan@example.com";
    assert_eq!(mail(&["link", "keeper"]), already);

    let shown: Value = serde_json::from_str(&home.says(&["friend", "show", "jordan"])).unwrap();
    for (key, value) in [
        ("id", json!(id)),
        ("trustLevel", json!("family")),
        ("role", json!("family")),
        ("admissionState", json!("active")),
        ("initiativePolicy", json!("proactive")),
        ("capabilityProfileId", json!("helper")),
        ("recordGeneration", json!(2)),
    ] {
        assert_eq!(shown[key], value, "{key}");
    }
    assert_eq!(shown["trustSource"]["level"], "family");
    assert_eq!(shown["externalIds"][0]["externalId"], "jordan@example.com");

    let gone = format!("unlinked email-address:jordan@example.com from {id}");
    assert_eq!(mail(&["friend", "unlink", "keeper"]), gone);
    let none = "identity not linked: email-address:jordan@example.com";
    assert_eq!(mail(&["friend", "unlink"]), none);
    let data = &home.json(&["friend", "list"])["data"]["friends"][0];
    assert_eq!(data["externalIds"], json!([]));
}

#[test]
fn a_change_keeps_the_rest_of_the_record_and_moves_its_generation() {
    let home = Home::new();
    let more = json!({"somethingNewer": [1], "delegationGrant": {"scope": "principal_commands"},
        "trustLevel": "family", "trustSource": {"level": "family", "how": "owner", "at": "t"}});
    home.friend("kit", "Kit", more);
    let before = home.record("kit");
    home.says(&["friend", "update", "kit", "--trust", "family"]);
    let same = home.record("kit");
    assert_eq!(same["trustSource"], before["trustSource"]);
    assert_eq!(same["delegationGrant"], before["delegationGrant"]);

    home.says(&["friend", "update", "kit", "--trust", "friend"]);
    let after = home.record("kit");
    for key in [
        "notes",
        "somethingNewer",
        "recordIncarnation",
        "externalIds",
    ] {
        assert_eq!(after[key], before[key], "{key}");
    }
    // friends refuses to write over a record whose generation moved since it read it.
    assert_eq!(after["recordGeneration"], 5);
    assert_eq!(after["trustSource"]["how"], "direct");
    assert!(after.get("delegationGrant").is_none(), "{after}");
}

#[test]
fn many_changes_at_once_all_hold() {
    let home = Home::new();
    home.friend("kit", "Kit", json!({}));
    std::thread::scope(|all| {
        for n in 0..6 {
            let home = &home;
            all.spawn(move || {
                let address = format!("kit{n}@example.com");
                home.says(&link(&["friend", "link"], "kit", "email-address", &address));
            });
        }
    });
    let record = home.record("kit");
    assert_eq!(record["externalIds"].as_array().unwrap().len(), 6);
    assert_eq!(record["recordGeneration"], 9);
}

#[test]
fn one_address_is_never_two_friends() {
    let home = Home::new();
    let number = json!({"externalIds": [
        {"provider": "imessage-handle", "externalId": "+12025550142"},
        {"provider": "aad", "externalId": "3f2b8c1e-5d4a-4b6c-8e7f-9a0b1c2d3e4f", "tenantId": "t1"},
    ]});
    home.friend("kit", "Kit", number);
    home.friend("sam", "Sam", json!({}));
    for (provider, id) in [
        ("imessage-handle", "+12025550142"),
        ("imessage-handle", "(202) 555-0142"),
        ("aad", "3F2B8C1E-5D4A-4B6C-8E7F-9A0B1C2D3E4F"),
    ] {
        let code = home.refuses(&link(&["friend", "link"], "sam", provider, id));
        assert_eq!(code, "linked_to_another", "{id}");
    }
    home.says(&link(
        &["friend", "link"],
        "sam",
        "email-address",
        "sam@example.com",
    ));
}

/// friends keeps a note of each address it linked, and puts it back on a record that lacks it.
#[test]
fn an_unlinked_address_stays_away() {
    let home = Home::new();
    let id = json!({"provider": "telegram-user", "externalId": "4455", "linkedAt": "2026-12-01T00:00:00.000Z"});
    let key = Sha256::digest(r#"["telegram-user","4455",null]"#);
    let digest: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let note = format!("friends/_external-id-claims/{digest}.json");
    home.friend("kit", "Kit", json!({}));
    home.friend("sam", "Sam", json!({"recordIncarnation": "another"}));
    let claim = json!({"friendId": "kit", "externalId": id, "state": "pending",
        "recordIncarnation": "0b7e1c52-6a8e-4f0e-9a53-1f4f3d2c1b0a"});
    home.write(&note, &claim.to_string());
    let shown = &home.json(&["friend", "show", "kit"])["data"];
    assert_eq!(shown["externalIds"][0]["externalId"], "4455");
    let taken = home.refuses(&link(&["friend", "link"], "sam", "telegram-user", "4455"));
    assert_eq!(taken, "linked_to_another");

    home.says(&link(&["friend", "unlink"], "kit", "telegram-user", "4455"));
    assert!(!home.root().join(&note).exists());
    let shown = &home.json(&["friend", "show", "kit"])["data"];
    assert_eq!(shown["externalIds"], json!([]));
}

#[test]
fn a_refusal_says_why_and_changes_nothing() {
    let home = Home::new();
    home.friend("kit", "Kit", json!({}));
    home.friend("alex-1", "Alex", json!({}));
    home.friend("alex-2", "Alex", json!({}));
    let reset = json!({"trustLevel": "stranger", "admissionState": "unverified",
        "trustReset": {"reason": "did_changed", "previousTrust": "family"}});
    home.friend("peer", "Peer", reset);
    home.write("friends/torn.json", "<<<<<<< a\n{}\n>>>>>>> b\n");
    for (args, code) in [
        (&["friend", "show", "nobody"][..], "friend_not_found"),
        (&["friend", "show", "torn"], "friend_unreadable"),
        (
            &["friend", "update", "alex", "--trust", "friend"],
            "friend_ambiguous",
        ),
        (&["friend", "update", "kit"], "nothing_to_change"),
        (
            &["friend", "update", "peer", "--admission", "active"],
            "friend_was_reset",
        ),
        (&["friend", "create", "--name", " "], "friend_unnamed"),
        (&["friend", "update", "kit", "--trust", "own"], "usage"),
        (&["friend", "show"], "usage"),
        (
            &link(&["friend", "link"], "kit", "pigeon", "coo")[..],
            "usage",
        ),
        (
            &link(&["friend", "link"], "kit", "aad", " ")[..],
            "no_address",
        ),
        (&["friend", "link", "--friend", "kit"], "usage"),
        (
            &[
                "link",
                "other",
                "--agent",
                "keeper",
                "--friend",
                "kit",
                "--provider",
                "aad",
                "--external-id",
                "x",
            ],
            "usage",
        ),
    ] {
        assert_eq!(home.refuses(args), code, "{args:?}");
    }
    let listed = home.says(&["friend", "list"]);
    let torn = "not listed: friends/torn.json can't be used: ";
    assert!(listed.contains(torn), "{listed}");
    // Shutting a peer out needs nothing, and raising its trust settles the reset.
    home.says(&["friend", "update", "peer", "--admission", "revoked"]);
    let both = ["--trust", "friend", "--admission", "active"];
    home.says(&[&["friend", "update", "peer"], &both[..]].concat());
    let peer = home.record("peer");
    assert!(peer.get("trustReset").is_none() && peer["admissionState"] == "active");
}

/// Two copies' records that git put in one file, each with the change, so they still join.
#[test]
fn a_change_holds_in_a_file_that_has_two_copies_records() {
    let home = Home::new();
    let pat = include_str!("../../ouro-core/tests/fixtures/merged-friend.jsonl");
    home.write("friends/pat.json", pat);
    home.says(&["friend", "update", "pat", "--trust", "friend"]);
    let shown = &home.json(&["friend", "show", "pat"])["data"];
    assert_eq!(shown["trustLevel"], "friend");
    assert_eq!(shown["notes"]["game"]["value"], "chess");
}

/// What the model was asked, each time.
#[derive(Default)]
struct Witness(Mutex<Vec<String>>);

impl ModelExecutor for Witness {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let asked = serde_json::to_string(request).unwrap();
        self.0.lock().unwrap().push(asked);
        SyntheticModel.complete(request, cancel)
    }
}

#[test]
fn a_running_agent_goes_by_the_change_from_the_next_message() {
    let home = Home::new();
    home.friend("kit", "Kit", json!({}));
    let witness = Arc::new(Witness::default());
    let daemon = Arc::new(Daemon::open(home.root()).unwrap());
    let _server =
        ControlServer::start(daemon, witness.clone(), None, ControlConfig::default()).unwrap();
    let client = ControlClient::from_descriptor(&read_descriptor(&home.root()).unwrap());
    let heard = |level: &str| {
        let message = json!({"message": "hello", "friend_id": "kit", "trust": "friend"});
        client.post_message("kit", &message).unwrap();
        let asked = witness.0.lock().unwrap().pop().unwrap();
        // The newest turn's own line about them comes last.
        let line = asked.rsplit("friend_context: Kit").next().unwrap();
        assert!(line.contains(&format!("trust: {level})")), "{line}");
    };
    heard("friend");
    home.says(&["friend", "update", "kit", "--trust", "acquaintance"]);
    heard("acquaintance");
    assert_eq!(home.record("kit")["trustLevel"], "acquaintance");
}

/// Nothing but the agent's own sync takes the file there.
#[cfg(unix)]
#[test]
fn a_change_made_while_it_runs_reaches_its_other_computer() {
    use crate::two_machines::{Machine, git, wait_for};
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path();
    git(world, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    let mut first = Machine::new(world, "first", "first");
    let mut second = Machine::new(world, "second", "first");
    let mail = "user.email=twin@example.com";
    let commit = ["-c", "user.name=twin", "-c", mail, "commit", "-qm", "First"];
    git(&first.root(), &["add", "-A"]);
    git(&first.root(), &commit);
    git(&first.root(), &["push", "-q", "origin", "main"]);
    git(&second.root(), &["fetch", "-q", "origin"]);
    git(&second.root(), &["reset", "-q", "--hard", "origin/main"]);

    first.start();
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["friend", "create", "--name", "Jordan", "--bundle"])
        .arg(first.root())
        .env("HOME", &first.home)
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    let id = said.strip_prefix("created: ").unwrap();
    let file = format!("friends/{}.json", id.split(' ').next().unwrap());
    // A sync runs at each start, and every quarter of an hour after that.
    let mut daemon = first.daemon.take().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    first.start();
    let pushed = || {
        let said = std::fs::read_to_string(first.root().join("state/bundle-sync.json")).ok()?;
        let said: Value = serde_json::from_str(&said).ok()?;
        assert!(said["problem"].is_null(), "{said}");
        let tree = Command::new("git")
            .arg("-C")
            .arg(world.join("remote.git"))
            .args(["cat-file", "-e", &format!("main:{file}")])
            .output();
        tree.unwrap().status.success().then_some(())
    };
    wait_for("the file on the remote", Duration::from_secs(90), pushed);
    second.start();
    let there = second.root().join(&file);
    let arrived = wait_for("the friend there", Duration::from_secs(90), || {
        std::fs::read(&there).ok()
    });
    assert_eq!(arrived, std::fs::read(first.root().join(&file)).unwrap());
}
