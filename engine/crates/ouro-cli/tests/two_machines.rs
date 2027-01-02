#![cfg(unix)]
//! One agent on two machines, as two real daemons on this one: each with its own home folder and
//! machine id, the second set up from a copy of the first one's database while the first runs.

use ouro_arc::{ArcStore, KIND_SCHEDULED_TASKS, ScheduledTask, bundle_db_path};
use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) struct Machine {
    pub(crate) home: PathBuf,
    pub(crate) daemon: Option<Child>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

pub(crate) fn wait_for<T>(what: &str, within: Duration, look: impl Fn() -> Option<T>) -> T {
    let give_up = Instant::now() + within;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").arg("-C").arg(dir).args(args).status();
    assert!(done.unwrap().success(), "git {args:?}");
}

impl Machine {
    /// A home folder with a machine id and the agent's bundle, its habit belonging to `habits_on`.
    pub(crate) fn new(world: &Path, name: &str, habits_on: &str) -> Self {
        let home = world.join(name);
        let machine = Self { home, daemon: None };
        let root = machine.root();
        let write = |path: PathBuf, text: String| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            machine.home.join(".ouro-cli/machine.json"),
            json!({"machineId": format!("machine_{name}"), "hostnameAliases": [format!("{name}.local")]})
                .to_string(),
        );
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "twin", "outward": lane, "inner": lane, "desk": false,
            "sync": {"enabled": true}});
        write(root.join("agent.json"), agent.to_string());
        write(root.join(".gitignore"), "state/\n".into());
        write(root.join("psyche/SOUL.md"), "Helpful.".into());
        write(
            root.join("habits/heartbeat.md"),
            format!(
                "---\ntitle: Heartbeat\ncadence: 7m\nmachine: {habits_on}\n---\nKeep the work moving.\n"
            ),
        );
        write(
            root.join("state/copies.key"),
            format!("{}=\n", "A".repeat(43)),
        );
        git(&root, &["init", "-q", "-b", "main"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                world.join("remote.git").to_str().unwrap(),
            ],
        );
        machine
    }

    pub(crate) fn root(&self) -> PathBuf {
        self.home.join("twin.ouro")
    }

    pub(crate) fn start(&mut self) {
        let daemon = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["up", "--foreground", "--synthetic", "--bundle"])
            .arg(self.root())
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = daemon.id();
        self.daemon = Some(daemon);
        wait_for("the daemon answers", Duration::from_secs(60), || {
            let desc = read_descriptor(&self.root()).filter(|d| d.pid == pid)?;
            let client = ControlClient::from_descriptor(&desc);
            client.health().is_ok().then_some(())
        });
    }

    /// What `tool` answers in a turn on this machine.
    fn tool(&self, tool: &str, input: &Value) -> String {
        let desc = read_descriptor(&self.root()).unwrap();
        let message = json!({"message": format!("/tool {tool} {input}"), "trust": "family"});
        let said = ControlClient::from_descriptor(&desc).post_message("desk", &message);
        said.unwrap().to_string()
    }

    fn store(&self) -> ArcStore {
        ArcStore::open(&bundle_db_path(&self.root())).unwrap()
    }

    fn remind(&self, title: &str, in_minutes: u64) -> String {
        let ask = json!({"title": title, "prompt": title, "in_minutes": in_minutes});
        self.tool("schedule_task", &ask);
        let tasks = self.store().list_scheduled_tasks().unwrap();
        tasks.into_iter().find(|t| t.title == title).unwrap().id
    }

    /// How many turns this machine itself ran for `chat`.
    fn ran(&self, chat: &str) -> usize {
        let turns = self.store().recent_turns(0, 300).unwrap();
        turns.iter().filter(|t| t.chat == chat).count()
    }
}

/// How often `file`'s command has started.
fn starts(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
}

fn backup_with_cut_off_watch(old: &Machine, new: &Machine) {
    let store = old.store();
    store.set_machine("machine_old").unwrap();
    let task: ScheduledTask = serde_json::from_value(json!({
        "id":"watch-build", "title":"Build", "prompt":"private instructions",
        "schedule":"when an event matches", "one_shot":true, "enabled":true,
        "machine_id":"machine_old", "created_at_ms":1, "next_run_ms":2, "status":"running"
    }))
    .unwrap();
    store.create_scheduled_task(&task).unwrap();
    store
        .put_record(
            ouro_arc::KIND_JOB_MONITORS,
            &task.id,
            &json!({
                "job_id":"", "command":"", "cwd":"", "wake_on":"event", "pattern":"build finished",
                "expires_at_ms":3, "max_wakes":1
            }),
        )
        .unwrap();
    let key = "scheduled:watch-build:2";
    let event = ouro_arc::InboundEvent {
        transport: "scheduler",
        idempotency_key: key,
        payload: &json!({"session":"scheduled:watch-build","owner":{"owner_pid":2_000_000_000}}),
    };
    store.record_inbound(&event, 2).unwrap();
    store.begin_turn(key, 3, 2).unwrap();
    store.backup_to(&bundle_db_path(&new.root())).unwrap();
}

#[test]
fn doctor_names_the_watch_and_cut_off_turn_after_a_restore_without_a_remote() {
    let dir = tempfile::tempdir().unwrap();
    let old = Machine::new(dir.path(), "old", "old");
    let mut new = Machine::new(dir.path(), "new", "old");
    git(&new.root(), &["remote", "remove", "origin"]);
    backup_with_cut_off_watch(&old, &new);
    let key = "scheduled:watch-build:2";
    let (root, home) = (new.root(), new.home.clone());
    let doctor = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--bundle"])
            .arg(&root)
            .args(args)
            .env("HOME", &home)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let cold = doctor(&[]);
    assert!(cold.contains("machine_old") && cold.contains(key), "{cold}");
    assert_eq!(new.store().machine().as_deref(), Some("machine_old"));
    new.start();
    let before = doctor(&[]);
    println!("{before}");
    assert!(
        before
            .lines()
            .any(|l| l.trim_start().starts_with("work ") && l.contains(" red "))
            && !before.contains("nothing stuck")
    );
    for name in ["machine_old", "watch-build", key, "declare_machine_lost"] {
        assert!(before.contains(name), "{name}: {before}");
    }
    let report = doctor(&["--json"]);
    assert!(report.contains(key) && !report.contains("private instructions"));
    assert_eq!(
        new.store().turn_attempt(key).unwrap().unwrap().status,
        ouro_arc::TurnStatus::Pending
    );
    // The offline model echoes only the start of the result. The daemon tests
    // check the complete tool answer, including the instructions for each watch.
    let said = new.tool("declare_machine_lost", &json!({"machine":"machine_old"}));
    assert!(said.contains("last contact unknown"), "{said}");
    assert_eq!(
        new.store().turn_attempt(key).unwrap().unwrap().status,
        ouro_arc::TurnStatus::Abandoned
    );
    let after = doctor(&[]);
    println!("{after}");
    assert!(after.contains("green  nothing stuck") && !after.contains(key));
    assert_eq!(
        old.store()
            .get_scheduled_task("watch-build")
            .unwrap()
            .unwrap()
            .body
            .status,
        "running"
    );
}

#[test]
fn a_returning_daemon_reads_the_loss_before_recovering_its_due_watch() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let mut old = Machine::new(dir.path(), "old", "old");
    let mut new = Machine::new(dir.path(), "new", "old");
    backup_with_cut_off_watch(&old, &new);
    new.start();
    wait_for("the new copy's first note", Duration::from_secs(30), || {
        Command::new("git")
            .current_dir(dir.path().join("remote.git"))
            .args([
                "--git-dir=.",
                "show-ref",
                "--verify",
                "--quiet",
                "refs/ouro/copies/machine_new",
            ])
            .status()
            .unwrap()
            .success()
            .then_some(())
    });
    let said = new.tool("declare_machine_lost", &json!({"machine":"machine_old"}));
    assert!(said.contains("last contact unknown"), "{said}");
    old.start();
    let store = old.store();
    assert_eq!(
        store
            .get_scheduled_task("watch-build")
            .unwrap()
            .unwrap()
            .body
            .status,
        "cancelled"
    );
    let turn = store
        .turn_attempt("scheduled:watch-build:2")
        .unwrap()
        .unwrap();
    assert_eq!(turn.status, ouro_arc::TurnStatus::Abandoned);
    assert_eq!(turn.attempts, 1, "the old wake never ran again");
    assert!(!old.remind("new work", 5).is_empty());
}

#[test]
fn a_live_monitor_and_a_running_turn_stay_on_their_machine() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let mut first = Machine::new(dir.path(), "old-mac", "old-mac");
    let mut second = Machine::new(dir.path(), "new-mac", "old-mac");
    first.start();
    let (watched, asked) = (dir.path().join("watched"), dir.path().join("asked"));
    let go_on = dir.path().join("go-on");
    let until_told = |file: &Path| {
        let (file, go_on) = (file.display(), go_on.display());
        format!("echo started >> {file}; until [ -e {go_on} ]; do sleep 1; done")
    };
    let watch = json!({"command": until_told(&watched), "wake_on": "exit"});
    first.tool("shell", &watch);
    let ask = json!({"command": until_told(&asked), "timeout_ms": 300_000});
    let (desc, message) = (
        read_descriptor(&first.root()).unwrap(),
        json!({"message": format!("/tool shell {ask}"), "trust": "family", "inbound_key": "asked"}),
    );
    let turn = std::thread::spawn(move || {
        ControlClient::from_descriptor(&desc).post_message("terminal", &message)
    });
    wait_for("both commands run", Duration::from_secs(30), || {
        (starts(&watched) == 1 && starts(&asked) == 1).then_some(())
    });
    let copy = bundle_db_path(&second.root());
    first.store().backup_to(&copy).unwrap();
    // On another machine the first one's process ids are nobody's.
    let nobody = 2_000_000_000;
    let db = rusqlite::Connection::open(&copy).unwrap();
    db.execute("UPDATE jobs SET pid = ?1", [nobody]).unwrap();
    db.execute(
        "UPDATE inbound_journal SET payload = json_set(payload, '$.owner.owner_pid', ?1)",
        [nobody],
    )
    .unwrap();
    drop(db);
    second.start();
    // It goes on with cut-off turns as it starts, and looks at its monitors every second.
    std::thread::sleep(Duration::from_secs(10));

    assert_eq!((starts(&watched), starts(&asked)), (1, 1), "ran again");
    let jobs = second.store().list_jobs(None).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].machine_id.as_deref(), Some("machine_old-mac"));
    let again = second.tool("shell", &json!({"command": "echo works"}));
    assert!(
        again.contains("works"),
        "the new machine is usable: {again}"
    );

    std::fs::write(&go_on, "").unwrap();
    assert!(turn.join().unwrap().is_ok(), "the turn ends on its machine");
    let monitor = first.store().list_scheduled_tasks().unwrap().remove(0).id;
    let chat = format!("scheduled:{monitor}");
    wait_for("its monitor wakes it", Duration::from_secs(90), || {
        (first.ran(&chat) == 1).then_some(())
    });
    assert_eq!(second.ran(&chat), 0);
    assert_eq!((starts(&watched), starts(&asked)), (1, 1), "ran again");
}

/// The tool server is installed on the first machine only, and that machine is then gone.
#[test]
fn a_moved_agent_is_told_what_stayed_behind() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let mut first = Machine::new(dir.path(), "old-mac", "old-mac");
    let mut second = Machine::new(dir.path(), "new-mac", "old-mac");
    let installed = std::env::current_exe().unwrap();
    for (machine, command) in [
        (&first, installed),
        (&second, dir.path().join("not-installed")),
    ] {
        let path = machine.root().join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        agent["mcpServers"] = json!({"notes": {
            "command": command,
            "args": ["--ignored", "--exact", "mcp_cli::mock_mcp_server", "--nocapture"],
            "env": {"MOCK_CALLS": dir.path().join("calls.log")},
        }});
        std::fs::write(&path, agent.to_string()).unwrap();
    }
    let moved = |machine: &Machine| -> (Option<i32>, Value) {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--moved", "--json", "--bundle"])
            .arg(machine.root())
            .env("HOME", &machine.home)
            .output()
            .unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code(), said["data"].clone())
    };
    let notes = |said: &Value| {
        let all = said["abilities"].as_array().unwrap();
        let mut found = all.iter().filter(|a| a["name"] == "notes tools");
        found.next().cloned().unwrap_or_else(|| panic!("{said}"))
    };

    first.start();
    let (_, said) = moved(&first);
    let here = notes(&said);
    assert_eq!(here["state"], "untried", "{said}");
    assert!(here["says"].as_str().unwrap().starts_with("running here"));
    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle"])
        .arg(first.root())
        .env("HOME", &first.home)
        .status();
    assert!(down.unwrap().success());
    first.daemon.take().unwrap().wait().unwrap();

    second.start();
    let said = wait_for("the old one's note", Duration::from_secs(90), || {
        let (code, said) = moved(&second);
        assert_eq!(said["ok"], false, "{said}");
        assert_eq!(code, Some(3), "{said}");
        let heard = said["compared_with"]["machines"].as_array()?;
        (!heard.is_empty()).then_some(said)
    });
    let left = notes(&said);
    assert_eq!(left["state"], "not_here", "{said}");
    let says = left["says"].as_str().unwrap();
    assert!(says.contains(" had it "), "{says}");
    assert!(left["fix"].is_string(), "{said}");
}

/// A temporary folder whose path leaves room for a socket's: macOS allows 103 bytes, and its own
/// temporary folder takes about half of them.
fn short_dir() -> tempfile::TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

/// `ouro-v2 clone` run on a computer whose home folder is `home`: its exit code and its answer.
fn clone_to(home: &Path, args: &[&str]) -> (Option<i32>, Value) {
    clone_with(home, args, &[])
}

fn clone_with(home: &Path, args: &[&str], env: &[(&str, &Path)]) -> (Option<i32>, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["clone", "--json"])
        .args(args)
        .envs(env.iter().copied())
        .env("HOME", home)
        .env("OURO_VAULT_UNLOCK_STORE", "plaintext-file")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    let answer = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {said}"));
    (out.status.code(), answer)
}

/// Stops the daemon `ouro-v2 clone` left running, also when the test fails.
struct StopsAt(PathBuf, PathBuf);

impl Drop for StopsAt {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["down", "--bundle"])
            .arg(&self.1)
            .env("HOME", &self.0)
            .output();
    }
}

/// An agent whose old computer ran it with a tool server and is now gone: its remote.
fn left_a_computer(world: &Path, vault: Option<&str>) -> String {
    git(world, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    let program = world.join("notes-server");
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &program).unwrap();
    let mut first = Machine::new(world, "old-mac", "old-mac");
    let path = first.root().join("agent.json");
    let mut agent: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let marked = json!({"engine": "rust-v2"}).to_string();
    std::fs::write(first.root().join("bundle-meta.json"), marked).unwrap();
    if let Some(url) = vault {
        agent["vault"] = json!({"email": "twin@example.com", "serverUrl": url});
        agent["senses"] = json!({"telegram": {"enabled": true}});
    }
    agent["mcpServers"] = json!({"notes": {
        "command": program,
        "args": ["--ignored", "--exact", "mcp_cli::mock_mcp_server", "--nocapture"],
        "env": {"MOCK_CALLS": world.join("calls.log")},
    }});
    std::fs::write(&path, agent.to_string()).unwrap();
    git(&first.root(), &["add", "-A"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    git(
        &first.root(),
        &[&who[..], &["commit", "-q", "-m", "agent"]].concat(),
    );
    git(&first.root(), &["push", "-q", "origin", "main"]);
    first.start();
    wait_for("its tool server", Duration::from_secs(60), || {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--moved", "--json", "--bundle"])
            .arg(first.root())
            .env("HOME", &first.home)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .contains("running here")
            .then_some(())
    });
    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle"])
        .arg(first.root())
        .env("HOME", &first.home)
        .status();
    assert!(down.unwrap().success());
    first.daemon.take().unwrap().wait().unwrap();
    std::fs::remove_file(&program).unwrap();
    world.join("remote.git").to_str().unwrap().to_string()
}

#[test]
fn a_clone_stops_at_a_locked_vault_goes_on_from_there_and_names_what_stayed_behind() {
    let dir = short_dir();
    let world = dir.path();
    let vault = ouro_vault::stand_in::StandIn::start("twin@example.com", "correct horse");
    let key = format!("{}=", "A".repeat(43));
    vault.put("runtime/copies-key", "twin", &key);
    let remote = left_a_computer(world, Some(&vault.url));
    let remote = remote.as_str();

    let home = world.join("new-mac");
    let bundle = home.join("AgentBundles/twin.ouro");
    std::fs::create_dir_all(&home).unwrap();
    let _stops = StopsAt(home.clone(), bundle.clone());
    let (code, said) = clone_to(&home, &[remote, "--agent", "twin"]);
    assert_eq!(code, Some(1), "{said}");
    assert_eq!(said["error"]["code"], "vault_locked", "{said}");
    assert_eq!(said["error"]["repair"]["actor"], "human-required", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("`ouro vault unlock --agent twin`"), "{fix}");
    assert!(
        fix.contains(&format!("clone {remote} --agent twin`")),
        "{fix}"
    );
    assert!(bundle.join("agent.json").is_file());
    assert!(!bundle.join("state/ouro.db").exists(), "it didn't start");

    vault.vault(&home, "twin");
    let (code, said) = clone_to(&home, &[remote, "--agent", "twin"]);
    let data = &said["data"];
    assert_eq!(data["fetched"], false, "{said}");
    assert_eq!(data["compared"], true, "{said}");
    let all = data["moved"]["abilities"].as_array().unwrap();
    let left = all.iter().find(|a| a["name"] == "notes tools").unwrap();
    assert_eq!(left["state"], "not_here", "{said}");
    assert!(
        left["says"].as_str().unwrap().contains(" had it "),
        "{said}"
    );
    assert_eq!(code, Some(3), "{said}");
    if cfg!(target_os = "macos") {
        // Nothing of it was kept in the vault.
        let channel = &data["channels"][0];
        assert_eq!(channel["sense"], "telegram", "{said}");
        assert_eq!(channel["state"], "needs_you", "{said}");
        let summary = said["summary"].as_str().unwrap();
        assert!(
            summary.ends_with("Not answering here yet: telegram."),
            "{summary}"
        );
    }
    assert!(
        said["summary"]
            .as_str()
            .unwrap()
            .starts_with("`twin` is here and running.")
    );
}

#[test]
fn a_clone_says_when_it_compared_nothing_and_a_running_daemon_takes_up_sync() {
    let dir = short_dir();
    let world = dir.path();
    let remote = left_a_computer(world, None);
    let home = world.join("new-mac");
    let bundle = home.join("AgentBundles/twin.ouro");
    std::fs::create_dir_all(&home).unwrap();
    let _stops = StopsAt(home.clone(), bundle.clone());
    let v2 = |words: &[&str]| {
        let ran = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(words)
            .arg("--bundle")
            .arg(&bundle)
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{words:?}: {ran:?}");
    };

    // Without a vault, the key comes by hand, before the agent starts.
    let (_, said) = clone_to(&home, &[&remote, "--agent", "twin"]);
    assert_eq!(said["error"]["code"], "key_missing", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("twin.ouro/state/copies.key"), "{fix}");
    assert!(fix.contains("--agent twin --stopped-there`"), "{fix}");
    assert!(bundle.join("state").is_dir());
    assert!(!bundle.join("state/ouro.db").exists(), "it didn't start");

    // When somebody says the old computer is gone, this one makes a key of its own.
    let (_, said) = clone_to(&home, &[&remote, "--agent", "twin", "--stopped-there"]);
    assert_eq!(said["data"]["fetched"], false, "{said}");
    assert_eq!(said["data"]["compared"], false, "{said}");
    let next = said["next"][0].to_string();
    assert!(
        next.contains("restart") && next.contains("copies key"),
        "{said}"
    );

    v2(&["down"]);
    let key = world.join("old-mac/twin.ouro/state/copies.key");
    std::fs::copy(key, bundle.join("state/copies.key")).unwrap();
    let path = bundle.join("agent.json");
    let mut agent: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    agent["sync"]["enabled"] = json!(false);
    std::fs::write(&path, agent.to_string()).unwrap();
    v2(&["up"]);
    // An earlier clone turned sync on, and stopped before the daemon took it up.
    agent["sync"]["enabled"] = json!(true);
    std::fs::write(&path, agent.to_string()).unwrap();
    // It is in the middle of a turn, so `restart` answers before the old daemon has stopped.
    let old = read_descriptor(&bundle).unwrap();
    let busy = ControlClient::from_descriptor(&old);
    let asks = busy.clone();
    let turn = std::thread::spawn(move || {
        let ask = json!({"message": r#"/tool shell {"command":"sleep 300"}"#, "trust": "family"});
        asks.post_message("desk", &ask)
    });
    wait_for("the turn runs", Duration::from_secs(60), || {
        let status = busy.status().ok()?;
        let turns = status["active_turns"].as_array()?;
        (!turns.is_empty()).then_some(())
    });
    let (code, said) = clone_to(&home, &[&remote, "--agent", "twin"]);
    assert_eq!(said["data"]["compared"], true, "{said}");
    assert_eq!(code, Some(3), "{said}");
    let new = read_descriptor(&bundle).expect("a daemon runs once the clone is done");
    assert_ne!(new.pid, old.pid, "the clone ended before the restart");
    let health = ControlClient::from_descriptor(&new).health().unwrap();
    assert_eq!(health["meets_copies"], true, "{health}");
    let _ = turn.join().unwrap();
}

#[test]
fn a_clone_that_cannot_be_an_agent_here_keeps_nothing_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path();
    let home = world.join("home");
    let kept = home.join("AgentBundles");
    let publish = |name: &str, files: &[(&str, &str)]| {
        let root = world.join(name);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        for (file, text) in files {
            std::fs::write(root.join(file), text).unwrap();
        }
        git(&root, &["add", "-A"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(&root, &[&who[..], &["commit", "-q", "-m", "all"]].concat());
        root.to_str().unwrap().to_string()
    };
    let v2 = ("bundle-meta.json", r#"{"engine": "rust-v2"}"#);
    let cases = [
        (publish("notes", &[("README.md", "hi")]), "not_an_agent"),
        (publish("old", &[("agent.json", "{}")]), "runs_on_v1"),
        (
            publish(
                "trunk",
                &[v2, ("agent.json", r#"{"sync": {"branch": "trunk"}}"#)],
            ),
            "branch_missing",
        ),
        (
            world.join("nowhere.git").to_str().unwrap().to_string(),
            "remote_unreachable",
        ),
    ];
    for (remote, code) in &cases {
        let (exit, said) = clone_to(&home, &[remote]);
        assert_eq!(said["error"]["code"], *code, "{said}");
        assert_eq!(exit, Some(1), "{said}");
        let left = std::fs::read_dir(&kept).unwrap().count();
        assert_eq!(left, 0, "{code} left something");
    }

    // ouro-v2's notes outlast a rollback, and v1 on the old computer doesn't read them.
    let vault = r#"{"sync": {"enabled": true}, "vault": {"email": "bo@example.com"}}"#;
    let v1 = ("bundle-meta.json", r#"{"runtimeVersion": "1.0.0"}"#);
    let back = publish("bo.ouro", &[v1, ("agent.json", vault)]);
    git(
        Path::new(&back),
        &["update-ref", "refs/ouro/copies/old", "HEAD"],
    );
    let (_, said) = clone_to(&home, &[&back]);
    assert_eq!(said["error"]["code"], "runs_on_v1", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("--delete <ref>`"), "{fix}");
    assert!(fix.contains(" --stopped-there`"), "{fix}");
    assert!(!kept.join("bo.ouro").exists());
    // Past that with somebody's word, and on to what stops it next.
    let other = world.join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let elsewhere = [("OURO_AGENT_HOME", other.as_path())];
    let (_, said) = clone_with(&home, &[&back, "--stopped-there"], &elsewhere);
    assert_eq!(said["error"]["code"], "vault_unusable", "{said}");

    // With that file kept out of git, a note says ouro-v2 runs it only while it is recent.
    let locked = r#"{"sync": {"enabled": true}, "vault": {"email": "cy@example.com", "serverUrl": "http://127.0.0.1:1"}}"#;
    let hidden = publish("cy.ouro", &[("agent.json", locked)]);
    let note = |made: &str| {
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let made = Command::new("git")
            .current_dir(&hidden)
            .args(who)
            .args(["commit-tree", "HEAD^{tree}", "-m", "note"])
            .envs((!made.is_empty()).then_some(("GIT_COMMITTER_DATE", made)))
            .output()
            .unwrap();
        let commit = String::from_utf8(made.stdout).unwrap();
        let to = ["update-ref", "refs/ouro/copies/old", commit.trim()];
        git(Path::new(&hidden), &to);
    };
    note("2026-01-01T00:00:00Z");
    let (_, said) = clone_with(&home, &[&hidden], &elsewhere);
    assert_eq!(said["error"]["code"], "runs_on_v1", "{said}");
    assert!(said.to_string().contains("last half hour"), "{said}");
    note("");
    let (_, said) = clone_to(&home, &[&hidden]);
    assert_eq!(said["error"]["code"], "vault_locked", "{said}");
    // It went back to v1 over there while this one waited for its vault.
    note("2026-01-01T00:00:00Z");
    let (_, said) = clone_to(&home, &[&hidden]);
    assert_eq!(said["error"]["code"], "runs_on_v1", "{said}");
    assert!(said.to_string().contains("last half hour"), "{said}");
    let (_, said) = clone_to(&home, &[&hidden, "--stopped-there"]);
    assert_eq!(said["error"]["code"], "vault_locked", "{said}");

    let remote = publish("ada.ouro", &[v2, ("agent.json", "{}")]);
    let taken = kept.join("ada.ouro");
    std::fs::create_dir_all(&taken).unwrap();
    std::fs::write(taken.join("agent.json"), r#"{"mine": true}"#).unwrap();
    let (_, said) = clone_to(&home, &[&remote]);
    assert_eq!(said["error"]["code"], "folder_taken", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("--agent <another name>"), "{fix}");
    assert!(!fix.contains("sign-in"), "{fix}");
    let (_, said) = clone_to(&home, &["https://me:s3cret@127.0.0.1:1/ada.git"]);
    assert_eq!(said["error"]["code"], "folder_taken", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("with the sign-in put back"), "{fix}");
    assert!(!said.to_string().contains("s3cret"), "{said}");
    let mine = std::fs::read_to_string(taken.join("agent.json")).unwrap();
    assert_eq!(mine, r#"{"mine": true}"#);
}

#[test]
fn a_clone_never_makes_two_that_answer_and_takes_a_new_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path();
    let home = world.join("home");
    let kept = home.join("AgentBundles");
    std::fs::create_dir_all(&home).unwrap();
    let source = world.join("ada.ouro");
    std::fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    // Its locked vault stops every clone before the agent starts.
    let publish = |sync: bool| {
        let agent = json!({"sync": {"enabled": sync}, "vault": {"email": "ada@example.com", "serverUrl": "http://127.0.0.1:1"}});
        std::fs::write(source.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(source.join("bundle-meta.json"), r#"{"engine": "rust-v2"}"#).unwrap();
        git(&source, &["add", "-A"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(
            &source,
            &[&who[..], &["commit", "-q", "-m", "all"]].concat(),
        );
    };
    let code = |said: &Value| said["error"]["code"].as_str().unwrap().to_string();
    let remote = source.to_str().unwrap();

    // The computer that runs it doesn't sync, so it couldn't hear of this one.
    publish(false);
    let (_, said) = clone_to(&home, &[remote]);
    assert_eq!(code(&said), "sync_off_there", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains(" --stopped-there`"), "{fix}");
    // An agent known only from its first backup never syncs, so it has to stop for good there.
    // Its remote is named after no agent, so no name here is the one it has there.
    assert!(fix.contains("no git remote called `origin`"), "{fix}");
    assert!(fix.contains("down --agent NAME`"), "{fix}");
    assert!(fix.contains("bot.ouro.v2.NAME.minder.plist"), "{fix}");
    assert!(fix.contains("disable ouro-v2-daemon-NAME.service"), "{fix}");
    assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 0);

    // A vault never opens for an agent kept elsewhere.
    let other = world.join("agents");
    std::fs::create_dir_all(&other).unwrap();
    let elsewhere = [("OURO_AGENT_HOME", other.as_path())];
    let (_, said) = clone_with(&home, &[remote, "--stopped-there"], &elsewhere);
    assert_eq!(code(&said), "vault_unusable", "{said}");
    assert!(said.to_string().contains("unset OURO_AGENT_HOME"), "{said}");
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);

    let (_, said) = clone_to(&home, &[remote, "--stopped-there"]);
    assert_eq!(code(&said), "vault_locked", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains(" --stopped-there`"), "{fix}");

    // It went back to v1 over there while this one waited for its vault.
    let meta = source.join("bundle-meta.json");
    std::fs::write(&meta, r#"{"runtimeVersion": "1.0.0"}"#).unwrap();
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = ["commit", "-q", "-a", "-m", "back"];
    git(&source, &[&who[..], &commit].concat());
    let (_, said) = clone_to(&home, &[remote]);
    assert_eq!(code(&said), "runs_on_v1", "{said}");
    publish(false);

    // One that is here isn't fetched again, by another name or another spelling.
    let spelled = format!("file://{remote}/");
    let (_, said) = clone_to(&home, &[&spelled, "--agent", "eve"]);
    assert_eq!(code(&said), "already_here", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("--agent ada`"), "{fix}");
    // It goes on through `clone`, whose checks `up` would skip.
    let (_, said) = clone_with(&home, &[remote], &elsewhere);
    assert_eq!(code(&said), "already_here", "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(
        fix.contains("unset OURO_AGENT_HOME, then run `ouro-v2 clone "),
        "{fix}"
    );
    assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 1);

    // A folder somebody set aside is no agent, so it doesn't stand in the way.
    let aside = kept.join("ada.ouro.old");
    std::fs::rename(kept.join("ada.ouro"), &aside).unwrap();
    // Unless its daemon still runs, which a new name doesn't stop.
    let daemon = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = daemon.local_addr().unwrap().to_string();
    let runs = json!({"pid": std::process::id(), "token": "t", "agent": "ada", "addr": addr,
        "started_at_ms": 1});
    let state = aside.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("daemon.json"), runs.to_string()).unwrap();
    let (_, said) = clone_to(&home, &[remote, "--stopped-there"]);
    assert_eq!(code(&said), "already_here", "{said}");
    assert!(said.to_string().contains("still runs from"), "{said}");
    let fix = said["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("move that one somewhere else first"), "{fix}");
    assert!(!kept.join("ada.ouro").exists());
    drop(daemon);
    std::fs::remove_file(state.join("daemon.json")).unwrap();
    let (_, said) = clone_to(&home, &[remote, "--stopped-there"]);
    assert_eq!(code(&said), "vault_locked", "{said}");
    assert!(aside.is_dir() && kept.join("ada.ouro").is_dir());

    // It goes on once the old computer has turned its sync on.
    let (_, said) = clone_to(&home, &[remote]);
    assert_eq!(code(&said), "sync_off_there", "{said}");
    publish(true);
    let (_, said) = clone_to(&home, &[remote]);
    assert_eq!(code(&said), "vault_locked", "{said}");

    // A sign-in that no longer works is replaced by the one given now, and neither is shown.
    let bundle = kept.join("ada.ouro");
    let old = "https://me:0ld@127.0.0.1:1/ada.git";
    git(&bundle, &["remote", "set-url", "origin", old]);
    let (_, said) = clone_to(
        &home,
        &["https://me:n'3w@127.0.0.1:1/ada.git", "--agent", "ada"],
    );
    assert_eq!(code(&said), "remote_unreachable", "{said}");
    assert!(!said.to_string().contains("0ld"), "{said}");
    assert!(!said.to_string().contains("3w"), "{said}");
    let new = "https://me:g00d@127.0.0.1:1/ada.git";
    let works = format!("[url \"{remote}\"]\n\tinsteadOf = {new}\n");
    std::fs::write(home.join(".gitconfig"), works).unwrap();
    let (_, said) = clone_to(&home, &[new, "--agent", "ada"]);
    assert_eq!(code(&said), "vault_locked", "{said}");
    let config = std::fs::read_to_string(bundle.join(".git/config")).unwrap();
    assert!(config.contains(new) && !config.contains(old), "{config}");
}

/// It takes about 13 minutes, so it only runs when asked for:
///
/// `cargo test -p ouro-cli --test ouro-cli two_machines -- --ignored --nocapture`
///
/// `ouro-daemon`'s `copies` tests check the same on a simulated clock in every pull request.
/// The updater goes by these when it decides whether a red line is the new build's doing.
#[test]
fn doctor_says_when_the_daemon_started_and_last_wrote_a_note() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let mut only = Machine::new(dir.path(), "mac", "mac");
    // A run of an hour that was killed, as the build before this one wrote it down.
    let record = only.root().join("state/progress.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    let killed = json!({"started_at_ms": 7, "moves": 1, "answered_ms": 7, "ticked_ms": 7,
        "written_ms": 7 + 60 * 60_000});
    std::fs::write(&record, killed.to_string()).unwrap();
    only.start();
    let started = read_descriptor(&only.root()).unwrap().started_at_ms;
    wait_for(
        "the daemon shows its progress",
        Duration::from_secs(60),
        || {
            let now: Value = serde_json::from_slice(&std::fs::read(&record).ok()?).ok()?;
            (now["started_at_ms"] == started).then_some(())
        },
    );
    let data = wait_for("doctor finds a note", Duration::from_secs(60), || {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--json", "--bundle"])
            .arg(only.root())
            .env("HOME", &only.home)
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let data = report["data"].clone();
        data["own_note"].is_object().then_some(data)
    });
    assert_eq!(data["started_ms"], started);
    assert_eq!(data["settled_run"], 7);
    let own = &data["own_note"];
    assert!(own["at_ms"].as_u64().unwrap() >= started, "{own}");
    assert!(own["age_ms"].as_u64().unwrap() < 5 * 60_000, "{own}");
    assert!(own["sent"].is_boolean(), "{own}");
}

/// Only the daemon's `PATH` may have git's folder: a shell somebody opens there can lack it.
#[test]
fn doctor_without_git_says_it_cannot_read_the_copies_notes() {
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path();
    git(world, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    let mut mac = Machine::new(world, "mac", "mac");
    let mut studio = Machine::new(world, "studio", "mac");
    mac.start();
    studio.start();
    let doctor = |args: &[&str], path: Option<&Path>| {
        let mut ask = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        ask.args(["doctor", "--json", "--bundle"]).arg(mac.root());
        ask.args(args).env("HOME", &mac.home);
        if let Some(path) = path {
            ask.env("PATH", path);
        }
        let out = ask.output().unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        report["data"].clone()
    };
    let copies = |data: &Value| {
        let mut lines = data["lines"].as_array().unwrap().iter();
        let line = lines.find(|l| l["area"] == "copies");
        line.unwrap_or_else(|| panic!("no `copies` line in {data}"))
            .clone()
    };
    wait_for("both copies are alive", Duration::from_secs(60), || {
        let data = doctor(&[], None);
        let says = copies(&data)["says"].to_string();
        (says.matches(": alive").count() == 2).then_some(())
    });

    let no_git = world.join("no-git");
    std::fs::create_dir(&no_git).unwrap();
    let line = copies(&doctor(&[], Some(&no_git)));
    let (says, fix) = (line["says"].to_string(), line["fix"].to_string());
    assert!(!says.contains("written no note"), "{line}");
    assert!(
        says.contains("can't be read") && says.contains("git"),
        "{line}"
    );
    assert!(fix.contains("PATH"), "{line}");
    assert_eq!(
        (&line["ok"], &line["unproven"]),
        (&json!(true), &json!(true))
    );
    let moved = doctor(&["--moved"], Some(&no_git));
    let unread = &moved["compared_with"]["unread"];
    assert!(
        unread.as_str().is_some_and(|why| why.contains("git")),
        "{moved}"
    );
    assert_eq!(moved["ok"], false);

    // What isn't a note stops git's listing on every machine that fetches it.
    let (remote, file) = (world.join("remote.git"), world.join("not-a-note"));
    std::fs::write(&file, "not a note").unwrap();
    let hash = Command::new("git")
        .args(["hash-object", "-w"])
        .arg(&file)
        .current_dir(&remote)
        .output()
        .unwrap();
    let blob = String::from_utf8(hash.stdout).unwrap();
    git(
        &remote,
        &["update-ref", "refs/ouro/copies/odd", blob.trim()],
    );
    let line = wait_for("the notes can't be listed", Duration::from_secs(60), || {
        let line = copies(&doctor(&[], None));
        line["says"]
            .to_string()
            .contains("can't be read")
            .then_some(line)
    });
    let named = line["says"].to_string().contains("`refs/ouro/copies/odd`");
    assert!(named, "{line}");
    assert!(line["fix"].to_string().contains("--delete"), "{line}");
    let said = mac.tool(
        "tune_habit",
        &json!({"id": "heartbeat", "machine": "studio"}),
    );
    assert!(said.contains("can't tell whether"), "{said}");
}

#[test]
#[ignore = "takes about 13 minutes of real time"]
fn a_task_and_a_habit_stay_on_their_machine_until_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let mut first = Machine::new(dir.path(), "old-mac", "old-mac");
    let mut second = Machine::new(dir.path(), "new-mac", "old-mac");
    first.start();
    let soon = ["bins", "post", "milk"].map(|title| first.remind(title, 5));
    let later = ["bread", "eggs", "tea"].map(|title| first.remind(title, 11));
    let copy = bundle_db_path(&second.root());
    first.store().backup_to(&copy).unwrap();
    // A run that was under way at the copy reads as interrupted there; it then fails on its own
    // machine, which will try it again.
    let set = |machine: &Machine, id: &str, change: &dyn Fn(&mut ScheduledTask)| {
        let store = machine.store();
        let mut kept = store.get_scheduled_task(id).unwrap().unwrap();
        change(&mut kept.body);
        let body = serde_json::to_value(&kept.body).unwrap();
        store
            .cas_update(KIND_SCHEDULED_TASKS, id, kept.generation, &body)
            .unwrap();
    };
    // Another reads as interrupted before it ever ran, as a clean-up of the copy can leave it.
    for id in [&soon[0], &later[0]] {
        set(&second, id, &|task| task.status = "interrupted".into());
    }
    set(&second, &soon[0], &|task| task.last_run_ms = Some(1));
    set(&first, &soon[0], &|task| task.last_run_ms = Some(2));
    let pulses = second.ran("habit:heartbeat");
    second.start();
    let began = Instant::now();
    let at = |minutes: u64| {
        std::thread::sleep(Duration::from_secs(minutes * 60).saturating_sub(began.elapsed()));
    };

    assert_eq!(second.store().machine().as_deref(), Some("machine_new-mac"));
    for task in second.store().list_scheduled_tasks().unwrap() {
        assert_eq!(task.machine_id.as_deref(), Some("machine_old-mac"));
    }

    at(7);
    for id in &soon {
        let chat = format!("scheduled:{id}");
        assert_eq!((first.ran(&chat), second.ran(&chat)), (1, 0), "{id}");
    }
    let habit = (first.ran("habit:heartbeat"), second.ran("habit:heartbeat"));
    println!("before the stop: the habit ran {habit:?} times");
    assert!(habit.0 >= 1 && habit.1 == pulses, "{habit:?}");

    let mut stopped = first.daemon.take().unwrap();
    let pid = stopped.id().to_string();
    Command::new("kill").arg(pid).status().unwrap();
    stopped.wait().unwrap();
    let within = Duration::from_secs(8 * 60);
    let later = later.map(|id| format!("scheduled:{id}"));
    for chat in &later {
        wait_for("the other machine takes over", within, || {
            (second.ran(chat) == 1).then_some(())
        });
        assert_eq!(first.ran(chat), 0);
    }
    wait_for("the other machine takes the habit over", within, || {
        (second.ran("habit:heartbeat") > pulses).then_some(())
    });
    for id in &soon {
        assert_eq!(second.ran(&format!("scheduled:{id}")), 0, "{id} ran again");
    }
    for chat in &later {
        assert_eq!(second.ran(chat), 1, "{chat} ran again");
    }
}
