//! v1's `move` and `presence` asked of ouro-v2 (`src/no_roster.rs`): v1's answer for an agent on
//! ouro-v2 with a doctor line that reaches it, v1's own command only where v1 reaches that very
//! bundle, the usual refusals for a wrong agent or a line in no form of v1's, and nothing written,
//! counted or started, all in a made-up home.

use ouro_cli::{EXIT_ERROR, EXIT_FINDINGS, EXIT_USAGE};
use ouro_core::ouro_cli::shell_word;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An agent on ouro-v2 that `ouro-v2 doctor` can check offline.
pub(crate) fn on_v2(home: &Path, name: &str) -> PathBuf {
    let root = home.join("AgentBundles").join(format!("{name}.ouro"));
    let lane = json!({"provider": "synthetic", "model": "m1"});
    let agent = json!({"name": name, "humanFacing": lane, "agentFacing": lane,
        "senses": {"cli": {"enabled": true}}});
    write(&root, "agent.json", &agent.to_string());
    write(
        &root,
        "bundle-meta.json",
        &json!({"engine": "rust-v2"}).to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

/// An agent on v1 in `folder`, as v1's daemon runs one: a vault, and nothing of ouro-v2's.
fn on_v1_in(folder: &Path, name: &str) -> PathBuf {
    let root = folder.join(format!("{name}.ouro"));
    let vault = json!({"email": "a@ouro.bot", "serverUrl": "https://vault.ouro.bot"});
    let agent = json!({"name": name, "enabled": true, "vault": vault});
    write(&root, "agent.json", &agent.to_string());
    root
}

pub(crate) fn on_v1(home: &Path, name: &str) -> PathBuf {
    on_v1_in(&home.join("AgentBundles"), name)
}

/// A daemon descriptor in `root` naming process `pid` at `addr`.
fn descriptor(root: &Path, pid: u32, addr: &str) {
    let desc = json!({"pid": pid, "token": "t", "agent": "a", "addr": addr, "started_at_ms": 1});
    write(root, "state/daemon.json", &desc.to_string());
}

pub(crate) struct Ran {
    pub(crate) exit: i32,
    pub(crate) out: String,
    pub(crate) err: String,
}

pub(crate) fn ouro_v2_with(home: &Path, env: &[(&str, &str)], args: &[&str]) -> Ran {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OURO_AGENT_HOME");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    Ran {
        exit: out.status.code().unwrap(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

fn ouro_v2(home: &Path, args: &[&str]) -> Ran {
    ouro_v2_with(home, &[], args)
}

pub(crate) fn json_of(ran: &Ran) -> Value {
    serde_json::from_str(ran.out.trim()).unwrap_or_else(|e| panic!("{e}: {}{}", ran.out, ran.err))
}

/// Every folder and file under `dir`, with what each file holds.
pub(crate) fn files(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(next) = todo.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                todo.push(path);
            } else {
                let held = std::fs::read(&path).unwrap();
                found.insert(path, Some(held));
            }
        }
    }
    found
}

/// Runs ouro-v2 where no v1 `ouro` can be found: only the system's own folders are searched.
pub(crate) fn without_v1(home: &Path, args: &[&str]) -> Ran {
    #[cfg(windows)]
    let system = format!(
        "{}\\System32",
        std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())
    );
    #[cfg(not(windows))]
    let system = "/usr/bin:/bin".to_string();
    ouro_v2_with(home, &[("PATH", &system)], args)
}

fn says_how_copies_are(ran: &Ran) {
    assert_eq!(ran.exit, EXIT_FINDINGS, "{}{}", ran.out, ran.err);
    let lines = json_of(ran)["data"]["lines"].clone();
    let copies = lines
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["area"] == "copies");
    assert!(copies.is_some(), "{lines}");
}

const NO_ROSTER: &str =
    "runs on ouro-v2, whose copies on several machines need no roster, home or handoff";

#[test]
fn an_agent_on_ouro_v2_is_sent_to_a_doctor_line_that_reaches_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let slugger = on_v2(home, "slugger");
    on_v1(home, "oldie");
    let before = files(home);
    let by_path = slugger.to_str().unwrap();
    for args in [
        &["move", "slugger", "here"][..],
        &[
            "presence",
            "join",
            "--agent",
            "slugger",
            "--role",
            "always-on",
        ],
        &["presence", "handoff", "teams", "mini", "--agent", "slugger"],
        &["presence", "status", "--agent", "slugger"],
        &[
            "presence", "failover", "take", "teams", "--agent", "slugger", "--reason", "down",
        ],
        &[
            "presence",
            "failover",
            "release",
            "teams",
            "--agent=slugger",
        ],
        // Named by nobody: the one agent on ouro-v2 here, as doctor itself finds it.
        &["presence", "status"],
    ] {
        let ran = ouro_v2(home, args);
        assert_eq!(ran.exit, EXIT_USAGE, "{args:?}: {}", ran.err);
        assert!(ran.out.is_empty(), "{args:?}: {}", ran.out);
        assert!(
            ran.err.contains(&format!("slugger {NO_ROSTER}")),
            "{args:?}: {}",
            ran.err
        );
        let fix =
            "Fix: run `ouro-v2 doctor --agent slugger`, which lists the copies and how each is.";
        assert!(ran.err.contains(fix), "{args:?}: {}", ran.err);
    }

    let ran = ouro_v2(
        home,
        &["presence", "status", "--agent", "slugger", "--json"],
    );
    let v = json_of(&ran);
    assert_eq!(ran.exit, EXIT_USAGE);
    assert_eq!(v["ok"], false);
    assert_eq!(v["state"], "refused");
    assert_eq!(v["action"], "presence status");
    assert_eq!(v["error"]["code"], "usage");
    assert_eq!(v["next"][0]["command"], "ouro-v2 doctor --agent slugger");
    // A path given stays that path.
    let ran = ouro_v2(
        home,
        &["presence", "status", "--bundle", by_path, "--json=true"],
    );
    let by_path_line = json_of(&ran)["next"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        by_path_line,
        format!("ouro-v2 doctor --bundle {}", shell_word(by_path))
    );
    assert_eq!(files(home), before, "an answer wrote something");

    // Each line it gives reaches slugger's bundle, with no v1 `ouro` to be found.
    says_how_copies_are(&without_v1(
        home,
        &["doctor", "--agent", "slugger", "--json"],
    ));
    says_how_copies_are(&without_v1(
        home,
        &["doctor", "--bundle", by_path, "--json"],
    ));

    // A value of one of ouro-v2's own flags is no command: `--show move` belongs to sessions.
    let ran = ouro_v2(home, &["--show", "move", "sessions", "--agent", "slugger"]);
    assert!(
        !format!("{}{}", ran.out, ran.err).contains("need no roster"),
        "{}{}",
        ran.out,
        ran.err
    );
}

#[test]
fn a_doctor_line_by_name_is_not_one_the_fleet_list_sends_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let slugger = on_v2(home, "slugger");
    // Run here, `ouro-v2 doctor --agent slugger` would check the copy on that machine instead.
    let fleet = json!({"agents": [{"agent": "slugger", "ssh": "elsewhere"}]});
    write(home, ".ouro-cli/fleet.json", &fleet.to_string());
    let ran = ouro_v2(home, &["move", "slugger", "here", "--json"]);
    assert_eq!(ran.exit, EXIT_USAGE);
    let line = json_of(&ran)["next"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    let path = slugger.to_str().unwrap();
    assert_eq!(
        line,
        format!("ouro-v2 doctor --bundle {}", shell_word(path))
    );
    says_how_copies_are(&without_v1(home, &["doctor", "--bundle", path, "--json"]));
}

#[test]
fn an_agent_only_the_fleet_list_knows_is_sent_to_the_doctor_line_that_reaches_it_there() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    on_v1(home, "oldie");
    // A new machine where slugger isn't cloned: `ouro-v2 doctor --agent slugger` checks it there.
    let fleet = json!({"agents": [
        {"agent": "slugger", "ssh": "old-mac"},
        {"agent": "butler", "ssh": "unraid", "engine": "v1"},
        // Doctor takes the first entry with this name that has a machine or runs on v1: here, v1's.
        {"agent": "twin", "ssh": "a", "engine": "v1"},
        {"agent": "twin", "ssh": "b"},
    ]});
    write(home, ".ouro-cli/fleet.json", &fleet.to_string());
    let before = files(home);
    for args in [
        &["move", "slugger", "here", "--json"][..],
        &["presence", "status", "--agent", "slugger", "--json"],
    ] {
        let ran = ouro_v2(home, args);
        assert_eq!(ran.exit, EXIT_USAGE, "{args:?}: {}", ran.out);
        let v = json_of(&ran);
        assert_eq!(v["next"][0]["command"], "ouro-v2 doctor --agent slugger");
        let message = v["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("slugger {NO_ROSTER}")),
            "{message}"
        );
        assert!(
            message.contains("fleet.json places it on old-mac"),
            "{message}"
        );
    }
    // One the fleet list runs on v1 elsewhere is no agent on ouro-v2, and isn't here either; nor
    // is one whose entry doctor would take is on v1, whatever a later entry says.
    for name in ["butler", "twin"] {
        let ran = ouro_v2(home, &["move", name, "here", "--json"]);
        assert_eq!(ran.exit, EXIT_ERROR, "{name}: {}", ran.out);
        assert_eq!(json_of(&ran)["error"]["code"], "agent_not_found", "{name}");
    }
    // A name repeated in the answer is redacted everywhere, its details too, in every form.
    let secret = "sk-proj-abcdefgh1234";
    for args in [
        &["move", secret, "here", "--json"][..],
        &["presence", "status", "--agent", secret, "--json"],
        &["presence", "join", "--agent", secret],
    ] {
        let ran = ouro_v2(home, args);
        assert_eq!(ran.exit, EXIT_ERROR, "{args:?}: {}{}", ran.out, ran.err);
        let said = format!("{}{}", ran.out, ran.err);
        assert!(
            said.contains("agent_not_found") || said.contains("no .ouro bundle"),
            "{said}"
        );
        assert!(!said.contains("abcdefgh1234"), "{args:?}: {said}");
    }
    // A path given is that path, whatever the fleet list says of its name.
    let nowhere = home.join("slugger.ouro");
    let ran = ouro_v2(
        home,
        &["presence", "join", "--bundle", nowhere.to_str().unwrap()],
    );
    assert_eq!(ran.exit, EXIT_ERROR);
    assert!(ran.err.contains("has no agent.json"), "{}", ran.err);
    assert_eq!(files(home), before, "an answer wrote something");
}

#[cfg(unix)]
#[test]
fn a_bundle_reached_through_a_link_still_gets_v1s_line() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let kept = on_v1_in(&home.join("kept"), "linked");
    std::fs::create_dir_all(home.join("AgentBundles")).unwrap();
    std::os::unix::fs::symlink(&kept, home.join("AgentBundles/linked.ouro")).unwrap();
    let ran = ouro_v2(
        home,
        &["presence", "status", "--bundle", kept.to_str().unwrap()],
    );
    assert_eq!(ran.exit, EXIT_USAGE);
    assert!(
        ran.err.contains("`ouro presence status --agent linked`"),
        "{}",
        ran.err
    );
}

#[test]
fn an_agent_on_v1_is_sent_back_to_v1_only_where_v1_reaches_that_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let oldie = on_v1(home, "oldie");
    on_v2(home, "slugger");
    // One elsewhere with the same name: v1's `ouro move oldie here` would move the other one.
    let other = on_v1_in(&home.join("other"), "oldie");
    // v1 leaves no descriptor; one whose process ended says nothing about which engine runs it.
    let ended = on_v1(home, "ended");
    let mut gone = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg("version")
        .spawn()
        .unwrap();
    gone.wait().unwrap();
    descriptor(&ended, gone.id(), "127.0.0.1:1");
    let before = files(home);
    let oldie_path = oldie.to_str().unwrap();
    for (args, v1) in [
        (&["move", "oldie", "here"][..], "ouro move oldie here"),
        (
            &[
                "presence",
                "join",
                "--agent",
                "oldie",
                "--role",
                "always-on",
                "--json",
            ][..],
            "ouro presence join --role always-on --agent oldie",
        ),
        (
            &["presence", "status", "--bundle", oldie_path, "--json=true"][..],
            "ouro presence status --json --agent oldie",
        ),
        (
            &[
                "presence",
                "failover",
                "take",
                "teams",
                "--agent=ended",
                "--json",
            ][..],
            "ouro presence failover take teams --agent ended",
        ),
    ] {
        let ran = ouro_v2(home, args);
        assert_eq!(ran.exit, EXIT_USAGE, "{args:?}: {}{}", ran.out, ran.err);
        let text = if ran.out.is_empty() {
            ran.err.clone()
        } else {
            assert_eq!(json_of(&ran)["next"][0]["command"], v1, "{args:?}");
            json_of(&ran)["error"]["message"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let problem = "runs on v1, and ouro-v2 keeps no roster, home or handoff for it";
        assert!(text.contains(problem), "{args:?}: {text}");
        assert!(!text.contains("runs on ouro-v2"), "{args:?}: {text}");
        assert!(
            text.contains(&format!("run it with v1's `ouro`: `{v1}`")),
            "{args:?}: {text}"
        );
    }

    let ran = ouro_v2(
        home,
        &[
            "presence",
            "join",
            "--bundle",
            other.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(ran.exit, EXIT_USAGE);
    let v = json_of(&ran);
    assert_eq!(v["next"], json!([]));
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("oldie runs on v1"), "{message}");
    assert!(message.contains("isn't there"), "{message}");
    assert!(!message.contains("`ouro presence"), "{message}");
    let agent_home = home.join("other");
    let ran = ouro_v2_with(
        home,
        &[("OURO_AGENT_HOME", agent_home.to_str().unwrap())],
        &["move", "oldie", "here"],
    );
    assert_eq!(ran.exit, EXIT_USAGE);
    assert!(
        ran.err
            .contains(&format!("and {} isn't there", other.display())),
        "{}",
        ran.err
    );
    assert!(!ran.err.contains("`ouro move"), "{}", ran.err);
    assert_eq!(files(home), before, "an answer wrote something");

    // While ouro-v2 serves a bundle, it is ouro-v2's whatever its files say (v1's runsOnOuroV2).
    let busy = on_v1(home, "busy");
    descriptor(&busy, std::process::id(), "127.0.0.1:1");
    let ran = ouro_v2(home, &["presence", "status", "--agent", "busy"]);
    assert_eq!(ran.exit, EXIT_USAGE);
    assert!(
        ran.err.contains(&format!("busy {NO_ROSTER}")),
        "{}",
        ran.err
    );
    assert!(
        ran.err.contains("`ouro-v2 doctor --agent busy`"),
        "{}",
        ran.err
    );
}

#[test]
fn a_wrong_agent_or_a_line_in_no_form_of_v1s_is_refused_with_nothing_suggested_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    on_v2(home, "slugger");
    on_v2(home, "ada");
    on_v1(home, "oldie");
    let before = files(home);

    let ran = ouro_v2(home, &["move", "nobody", "here", "--json"]);
    assert_eq!(ran.exit, EXIT_ERROR);
    let v = json_of(&ran);
    assert_eq!(v["action"], "move");
    assert_eq!(v["error"]["code"], "agent_not_found");
    assert_eq!(v["error"]["thing"], "move nobody here");
    // `move` takes its agent as a word, so the fix names no flag it would refuse.
    let fix = v["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("`ouro-v2 move <name> here`"), "{v}");
    assert!(fix.contains("slugger"), "{v}");
    assert!(!fix.contains("--agent") && !fix.contains("--bundle"), "{v}");
    assert!(!ran.out.contains("doctor --agent nobody"), "{}", ran.out);

    let ran = ouro_v2(home, &["move", "../slugger", "here"]);
    assert_eq!(ran.exit, EXIT_USAGE);
    assert!(ran.err.contains("move ../slugger here"), "{}", ran.err);
    assert!(ran.err.contains("plain bundle name"), "{}", ran.err);
    assert!(!ran.err.contains("--agent"), "{}", ran.err);

    // Two agents on ouro-v2 and neither named: it says which to name, as doctor does.
    let ran = ouro_v2(home, &["presence", "status", "--json"]);
    assert_eq!(ran.exit, EXIT_ERROR);
    let v = json_of(&ran);
    assert_eq!(v["error"]["code"], "which_agent");
    assert_eq!(v["error"]["valid"], json!(["ada", "slugger"]));

    let nowhere = home.join("nowhere.ouro");
    let ran = ouro_v2(
        home,
        &["presence", "join", "--bundle", nowhere.to_str().unwrap()],
    );
    assert_eq!(ran.exit, EXIT_ERROR);
    assert!(
        ran.err.contains("has no agent.json, so it isn't an agent"),
        "{}",
        ran.err
    );

    // v1 takes none of these either; an answer to a guess could drop what was asked, such as --dry-run.
    for args in [
        &["move", "oldie", "here", "--dry-run"][..],
        &["presence", "join", "--agent", "oldie", "--dry-run"],
        &["presence", "status", "--agent", "oldie", "--json=false"],
        &["move", "slugger", "here", "--agent", "ada"],
        &["move", "here", "--agent", "slugger"],
        &["presence", "--agent", "slugger"],
        &["presence", "failover", "--agent", "slugger"],
        &["presence", "lcoation", "office"],
        &["presence", "location", "--json"],
    ] {
        let ran = ouro_v2(home, args);
        // With --json the refusal is the JSON answer on stdout; without, a line on stderr.
        let said = format!("{}{}", ran.out, ran.err);
        assert_eq!(ran.exit, EXIT_USAGE, "{args:?}: {said}");
        assert!(said.contains("unknown command"), "{args:?}: {said}");
        assert!(!said.contains("need no roster"), "{args:?}: {said}");
        assert!(!said.contains("run it with v1's"), "{args:?}: {said}");
    }
    assert_eq!(files(home), before, "an answer wrote something");
}

#[test]
fn a_location_for_this_machine_is_not_saved_since_nothing_on_ouro_v2_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    on_v2(home, "slugger");
    let before = files(home);

    let ran = ouro_v2(home, &["presence", "location", "office"]);
    assert_eq!(ran.exit, EXIT_USAGE);
    assert_eq!(
        ran.err.trim(),
        "ouro-v2: presence location: agents on ouro-v2 read no location for this machine, so nothing was saved. Fix: none is needed for them; for agents on v1, `ouro presence location office` saves it."
    );

    let ran = ouro_v2(
        home,
        &[
            "presence", "location", "office", "--agent", "slugger", "--json",
        ],
    );
    let v = json_of(&ran);
    assert_eq!(v["state"], "refused");
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .contains("`ouro presence location office`"),
        "{v}"
    );
    assert_eq!(files(home), before, "a location was saved");
    assert!(!home.join(".ouro-cli").exists());
}

#[test]
fn an_answer_reaches_no_running_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let slugger = on_v2(home, "slugger");
    // A daemon that would hear any use counted for slugger.
    let daemon = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    daemon.set_nonblocking(true).unwrap();
    descriptor(
        &slugger,
        std::process::id(),
        &daemon.local_addr().unwrap().to_string(),
    );
    for args in [
        &["move", "slugger", "here"][..],
        &["presence", "status", "--agent", "slugger", "--json"],
        &["presence", "location", "office", "--agent", "slugger"],
    ] {
        assert_eq!(ouro_v2(home, args).exit, EXIT_USAGE, "{args:?}");
    }
    let heard = daemon.accept().map(|_| ()).map_err(|e| e.kind());
    assert_eq!(heard, Err(std::io::ErrorKind::WouldBlock));
}

#[test]
fn help_on_v1s_commands_shows_the_command_list() {
    let tmp = tempfile::tempdir().unwrap();
    for line in [
        &["presence", "status", "--help"][..],
        &["move", "ada", "here", "--help"],
        &["help", "presence"],
    ] {
        let ran = ouro_v2(tmp.path(), line);
        assert_eq!(ran.exit, 0, "{line:?}: {}{}", ran.out, ran.err);
        assert!(ran.out.contains("ouro-v2 <command> --help"), "{}", ran.out);
    }
    let unknown = ouro_v2(tmp.path(), &["presense", "--help"]);
    assert_eq!(unknown.exit, EXIT_USAGE, "{}{}", unknown.out, unknown.err);
}
