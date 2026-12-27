#![cfg(unix)]
//! One agent on two machines, as two real daemons on this one: each with its own home folder and
//! machine id, the second set up from a copy of the first one's database while the first runs.

use ouro_arc::{ArcStore, KIND_SCHEDULED_TASKS, ScheduledTask, bundle_db_path};
use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Machine {
    home: PathBuf,
    root: PathBuf,
    daemon: Option<Child>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

fn wait_for<T>(what: &str, within: Duration, look: impl Fn() -> Option<T>) -> T {
    let give_up = Instant::now() + within;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git").arg("-C").arg(dir).args(args).status();
    assert!(done.unwrap().success(), "git {args:?}");
}

impl Machine {
    /// A home folder with a machine id and the agent's bundle, its habit belonging to `habits_on`.
    fn new(world: &Path, name: &str, habits_on: &str) -> Self {
        Self::with_key(world, name, habits_on, true)
    }

    fn with_key(world: &Path, name: &str, habits_on: &str, has_key: bool) -> Self {
        let home = world.join(name);
        let root = if has_key {
            home.join("twin.ouro")
        } else {
            home.join("AgentBundles/twin.ouro")
        };
        let machine = Self {
            home,
            root,
            daemon: None,
        };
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
        let mut agent = json!({"name": "twin", "outward": lane, "inner": lane, "desk": false,
            "sync": {"enabled": true}});
        if has_key {
            write(
                root.join("state/copies.key"),
                format!("{}=\n", "A".repeat(43)),
            );
        } else {
            // No unlock in this home. Without a configured vault the daemon makes a key.
            agent["vault"] =
                json!({"serverUrl":"http://127.0.0.1:0","email":"fixture@example.invalid"});
        }
        write(root.join("agent.json"), agent.to_string());
        write(root.join(".gitignore"), "state/\n".into());
        write(root.join("psyche/SOUL.md"), "Helpful.".into());
        write(
            root.join("habits/heartbeat.md"),
            format!(
                "---\ntitle: Heartbeat\ncadence: 7m\nmachine: {habits_on}\n---\nKeep the work moving.\n"
            ),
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

    fn root(&self) -> PathBuf {
        self.root.clone()
    }

    fn start(&mut self) {
        self.start_with(&["--synthetic"]);
    }

    fn start_with(&mut self, flags: &[&str]) {
        let daemon = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .current_dir(self.root())
            .args(["up", "--foreground"])
            .args(flags)
            .arg("--bundle")
            .arg(self.root())
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("OURO_VAULT_UNLOCK_STORE", "sealed-file")
            .env_remove("OURO_AGENT_HOME")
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

fn private_remote(world: &Path) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let remote = world.join("remote.git");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&remote)
        .unwrap();
    git(world, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    remote
}

fn bare(remote: &Path, args: &[&str], input: Option<&Value>) -> String {
    use std::io::Write;
    let mut git = Command::new("git")
        .arg("--git-dir")
        .arg(remote)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(value) = input {
        git.stdin
            .take()
            .unwrap()
            .write_all(value.to_string().as_bytes())
            .unwrap();
    }
    let out = git.wait_with_output().unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn a_different_home_sees_a_keyless_start_before_a_blocked_merge_and_its_stop() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let a = Machine::new(dir.path(), "watcher", "watcher");
    let mut b = Machine::with_key(dir.path(), "spare", "spare", false);
    let root = b.root();
    std::fs::write(root.join(".git/MERGE_HEAD"), "").unwrap();
    let doctor = || run(&a.home, &a.root(), &["doctor"])["data"].clone();
    b.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let first = doctor();
    let start = &first["copy_starts"][0];
    assert_eq!(start["machine"], "machine_spare", "{first}");
    assert_eq!(start["name"], "spare.local");
    assert!(start["build"].as_str().unwrap().starts_with("ouro-v2 "));
    assert!(start["started_ms"].is_u64() && start["last_seen_ms"].is_u64());
    assert_eq!(start["stopped"], false);
    assert_eq!(first["copies"], json!([]));
    assert!(
        first["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["area"] == "copies" && l["ok"] == false)
    );
    let local = wait_for(
        "stuck merge and missing key",
        Duration::from_secs(15),
        || {
            let data = run(&b.home, &root, &["doctor"])["data"].clone();
            (data["sync"]["failed_since_ms"].is_u64()
                && data["local_copies"][0]["note_problem"].is_string())
            .then_some(data)
        },
    );
    assert!(
        local["sync"]["problem"]
            .as_str()
            .unwrap()
            .contains("MERGE_HEAD")
    );
    assert!(
        local["local_copies"][0]["note_problem"]
            .as_str()
            .unwrap()
            .contains("no key")
    );
    assert!(start["started_ms"].as_u64() <= local["sync"]["failed_since_ms"].as_u64());
    assert!(!root.join("state/copies.key").exists());
    let observed = doctor()["copy_starts"][0].clone();
    let oid = observed["observation"].as_str().unwrap();
    let raw = bare(&remote, &["cat-file", "blob", oid], None);
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record.as_object().unwrap().len(), 6);
    assert_eq!(record["machine"], "machine_spare");
    for key in [
        "machine",
        "name",
        "build",
        "started_ms",
        "last_seen_ms",
        "stopped",
    ] {
        assert_eq!(record[key], observed[key]);
    }
    assert_eq!(
        run(&a.home, &a.root(), &["down", "--confirm-gone", oid])["ok"],
        false
    );
    assert_eq!(run(&b.home, &root, &["down"])["ok"], true);
    assert!(b.daemon.take().unwrap().wait().unwrap().success());
    let stopped = doctor();
    assert_eq!(stopped["copy_starts"][0]["stopped"], true, "{stopped}");
    assert!(
        !stopped["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["area"] == "copy start")
    );
    b.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let returned = doctor();
    let starts = returned["copy_starts"].as_array().unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["stopped"], false);
    assert!(starts[0]["started_ms"].as_u64() > start["started_ms"].as_u64());
    assert_eq!(run(&b.home, &root, &["down"])["ok"], true);
    assert!(b.daemon.take().unwrap().wait().unwrap().success());
}

#[test]
fn an_unpublished_start_warns_its_starter_but_keeps_answering() {
    let dir = tempfile::tempdir().unwrap();
    let mut b = Machine::with_key(dir.path(), "isolated", "isolated", false);
    // Its named local remote doesn't exist.
    b.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let up = run(&b.home, &b.root(), &["up", "--synthetic"]);
    assert_eq!(up["ok"], true);
    let warning = up["data"]["start_warning"].as_str().unwrap();
    assert!(up["summary"].as_str().unwrap().contains(warning));
    assert!(!warning.contains(dir.path().to_str().unwrap()));
    let client = ControlClient::from_descriptor(&read_descriptor(&b.root()).unwrap());
    let answer = client
        .post_message("desk", &json!({"message":"hello"}))
        .unwrap();
    assert_eq!(answer["text"], "synthetic reply: hello");
    assert_eq!(run(&b.home, &b.root(), &["down"])["ok"], true);
    assert!(b.daemon.take().unwrap().wait().unwrap().success());
}

#[test]
fn a_gone_report_only_retires_the_exact_silent_observation() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let a = Machine::new(dir.path(), "observer", "observer");
    let doctor = || run(&a.home, &a.root(), &["doctor"])["data"].clone();
    let reference = "refs/ouro/starts/machine_elsewhere/fade";
    let mut value = json!({"machine":"machine_elsewhere","name":"elsewhere.local","build":"ouro-v2 0.1.0 (fixture)","started_ms":1000,"last_seen_ms":2000,"stopped":false});
    let put = |reference: &str, value: &Value| {
        let oid = bare(&remote, &["hash-object", "-w", "--stdin"], Some(value));
        bare(&remote, &["update-ref", reference, &oid], None);
        oid
    };
    let oid = put(reference, &value);
    let first = doctor();
    assert_eq!(first["copy_starts"][0]["silent"], true);
    let away = dir.path().join("away.git");
    std::fs::rename(&remote, &away).unwrap();
    let offline = doctor();
    assert_eq!(offline["copy_starts"], first["copy_starts"]);
    assert!(offline["starts_error"].is_string());
    std::fs::rename(&away, &remote).unwrap();
    assert_eq!(
        run(&a.home, &a.root(), &["down", "--confirm-gone", &oid])["ok"],
        true
    );
    assert_eq!(bare(&remote, &["rev-parse", reference], None), oid);
    let reported = doctor();
    let gone = &reported["copy_starts"][0]["reported_gone"];
    assert_eq!(gone["by"], "machine_observer");
    assert!(gone["at_ms"].is_u64());
    assert!(
        !reported["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["area"] == "copy start")
    );
    value["last_seen_ms"] = json!(3000);
    put(reference, &value);
    let back = doctor();
    assert!(back["copy_starts"][0]["reported_gone"].is_null());
    assert!(
        back["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["area"] == "copy start")
    );
    assert_eq!(
        run(&a.home, &a.root(), &["down", "--confirm-gone", &oid])["ok"],
        false
    );
    value["senses"] = json!(["imessage"]);
    value["alive"] = json!(true);
    put("refs/ouro/starts/machine_elsewhere/bad", &value);
    let invalid = doctor();
    assert!(invalid["starts_error"].is_string());
    assert_eq!(invalid["copy_starts"].as_array().unwrap().len(), 1);
    assert_eq!(invalid["copies"], json!([]));
}

fn run(home: &Path, bundle: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(args)
        .arg("--bundle")
        .arg(bundle)
        .arg("--json")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("OURO_VAULT_UNLOCK_STORE", "sealed-file")
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

#[test]
fn doctor_finds_a_sibling_without_notes_until_down_confirms_its_stop() {
    let dir = tempfile::tempdir().unwrap();
    let mut copy = Machine::new(dir.path(), "desk", "desk");
    let root = copy.root();
    let home = copy.home.clone();
    let sibling = home.join("usual.ouro");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::copy(root.join("agent.json"), sibling.join("agent.json")).unwrap();
    let doctor = || run(&home, &sibling, &["doctor"])["data"].clone();
    assert_eq!(run(&home, &root, &["up", "--check"])["ok"], true);
    assert_eq!(doctor()["local_copies"], json!([]));
    std::fs::write(root.join("state/copies.key"), "not a key").unwrap();
    copy.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let first = wait_for(
        "local start before a shared note",
        Duration::from_secs(20),
        || {
            let data = doctor();
            data["local_copies"][0]["failed_since_ms"]
                .is_u64()
                .then_some(data)
        },
    );
    let record = &first["local_copies"][0];
    assert_eq!(record["machine"], "machine_desk");
    assert_eq!(record["name"], "desk.local");
    assert!(record["build"].as_str().unwrap().contains("ouro-v2"));
    assert_eq!(record["test_copy"], false);
    assert!(record["note_problem"].as_str().unwrap().contains("no key"));
    assert_eq!(record["silent"], false);
    assert!(record["stopped_ms"].is_null());
    assert!(
        record["stop"]
            .as_str()
            .unwrap()
            .contains(root.to_str().unwrap())
    );
    assert_eq!(first["copies"]["off"], "no_remote");
    assert_eq!(
        run(&home, &root, &["up", "--test-copy"])["error"]["code"],
        "test_copy"
    );
    std::fs::create_dir_all(sibling.join("state")).unwrap();
    std::fs::copy(
        root.join("state/daemon.json"),
        sibling.join("state/daemon.json"),
    )
    .unwrap();
    // A mark is not proof of what an already running daemon does.
    std::fs::write(sibling.join("state/test-copy"), "").unwrap();
    assert_eq!(
        run(&home, &sibling, &["status"])["error"]["code"],
        "test_copy_unconfirmed"
    );
    assert_eq!(doctor()["isolation_unconfirmed"], true);
    assert_eq!(
        run(&home, &sibling, &["down"])["error"]["code"],
        "stop_failed"
    );
    let client = ControlClient::from_descriptor(&read_descriptor(&root).unwrap());
    assert!(
        client.health().is_ok(),
        "the daemon in the original bundle must stay up"
    );

    let mut child = copy.daemon.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let quiet = doctor();
    assert_eq!(quiet["local_copies"][0]["silent"], true);
    assert!(quiet["local_copies"][0]["stopped_ms"].is_null());
    assert!(quiet["lines"].as_array().unwrap().iter().any(|l| {
        let says = l["says"].as_str().unwrap();
        says.contains("not confirmed stopped") && says.contains("ouro-v2 down --bundle")
    }));
    assert_eq!(run(&home, &root, &["down"])["ok"], true);
    let stopped = doctor();
    assert!(stopped["local_copies"][0]["stopped_ms"].is_u64());
    assert!(stopped["local_copies"][0]["stop"].is_null());
    copy.start_with(&["--synthetic", "--sense-socket", "state/restarted.sock"]);
    let back = doctor();
    assert_ne!(back["local_copies"][0]["pid"], record["pid"]);
    assert!(back["local_copies"][0]["stopped_ms"].is_null());
    assert_eq!(run(&home, &root, &["down"])["ok"], true);
    assert!(copy.daemon.take().unwrap().wait().unwrap().success());
}

#[test]
fn test_copy_never_connects_senses_publishes_notes_or_runs_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let mut copy = Machine::new(dir.path(), "test", "test");
    let root = copy.root();
    let config = root.join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    agent["senses"] = json!({"imessage": {"enabled": true}, "teams": {"enabled": true}});
    std::fs::write(&config, agent.to_string()).unwrap();
    copy.start_with(&["--test-copy"]);
    let desc = read_descriptor(&root).unwrap();
    let client = ControlClient::from_descriptor(&desc);
    assert!(desc.sense_socket.is_none());
    assert_eq!(client.health().unwrap()["test_copy"], true);
    assert_eq!(client.status().unwrap()["ready"], false);
    let attempt = json!({"message": "/tool send_message {}", "trust":"family"});
    for error in [
        client.post_message("test", &attempt).unwrap_err(),
        client.stream_turn(&attempt).unwrap_err(),
    ] {
        assert!(error.starts_with("HTTP 403: test copy"), "{error}");
    }
    let ask = |args: &[&str]| run(&copy.home, &root, args);
    let data = &ask(&["doctor"])["data"];
    assert_eq!(data["test_copy"], true);
    assert_eq!(data["local_copies"][0]["test_copy"], true);
    assert_eq!(ask(&["status"])["data"]["test_copy"], true);
    assert_eq!(
        ask(&["run-turn", "--local", "--session", "x", "--message", "hi"])["error"]["code"],
        "test_copy"
    );
    assert_eq!(ask(&["down"])["ok"], true);
    assert!(copy.daemon.take().unwrap().wait().unwrap().success());
    assert!(ask(&["doctor"])["data"]["local_copies"][0]["stopped_ms"].is_u64());
    assert_eq!(ask(&["up", "--synthetic"])["error"]["code"], "test_copy");
    assert_eq!(ask(&["chat", "--local"])["error"]["code"], "test_copy");
    assert!(bare(&remote, &["for-each-ref", "refs/ouro/"], None).is_empty());
    for path in [
        "state/sense.sock",
        "state/copies.git",
        "state/bundle-sync.json",
    ] {
        assert!(!root.join(path).exists(), "{path}");
    }
}

/// How often `file`'s command has started.
fn starts(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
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

/// It takes about 13 minutes, so it only runs when asked for:
///
/// `cargo test -p ouro-cli --test ouro-cli two_machines -- --ignored --nocapture`
///
/// `ouro-daemon`'s `copies` tests check the same on a simulated clock in every pull request.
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
