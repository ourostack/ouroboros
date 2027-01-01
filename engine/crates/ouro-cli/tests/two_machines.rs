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

    fn root(&self) -> PathBuf {
        self.home.join("twin.ouro")
    }

    fn start(&mut self) {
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
