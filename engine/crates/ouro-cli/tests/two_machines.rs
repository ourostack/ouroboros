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
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.home.join("daemon.log"));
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
            .stderr(log.unwrap())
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

/// The bundle's remote, empty.
fn private_remote(world: &Path) -> PathBuf {
    git(world, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    world.join("remote.git")
}

/// Has `machine` reach the remote over git's SSH transport, with an `ssh` that runs the far end
/// here. A file beside it named `ssh.down` makes the host unreachable, `ssh.slow` has it take the
/// connection and never answer, and `ssh.readonly` has it refuse writes the way GitHub does.
fn over_ssh(world: &Path, machine: &Machine) {
    use std::os::unix::fs::PermissionsExt;
    let ssh = world.join("ssh");
    std::fs::write(
        &ssh,
        r#"#!/bin/sh
for wanted; do :; done
if [ -e "$0.down" ]; then
  echo "ssh: connect to host bundles.invalid port 22: Connection refused" >&2
  exit 255
fi
if [ -e "$0.slow" ]; then
  exec sleep 60
fi
case "$wanted" in
  git-receive-pack*) if [ -e "$0.readonly" ]; then
    echo "ERROR: Write access to repository not granted." >&2
    exit 1
  fi ;;
esac
exec sh -c "$wanted"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let root = machine.root();
    let url = format!(
        "ssh://git@bundles.invalid{}",
        world.join("remote.git").display()
    );
    git(&root, &["remote", "set-url", "origin", &url]);
    git(&root, &["config", "core.sshCommand", ssh.to_str().unwrap()]);
}

fn bare(remote: &Path, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let mut git = Command::new("git")
        .args(["-c", "user.name=ouro", "-c", "user.email=twin@ouro.local"])
        .arg("--git-dir")
        .arg(remote)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    git.stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = git.wait_with_output().unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The lines doctor prints about `area`.
fn named(report: &Value, area: &str) -> Vec<String> {
    let lines = report["lines"].as_array().unwrap();
    let about = lines.iter().filter(|l| l["area"] == area);
    about
        .map(|l| l["says"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn doctor_names_a_keyless_copy_with_a_stuck_merge_on_another_machine_until_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let a = Machine::new(dir.path(), "watcher", "watcher");
    let mut b = Machine::with_key(dir.path(), "spare", "spare", false);
    over_ssh(dir.path(), &a);
    over_ssh(dir.path(), &b);
    let root = b.root();
    std::fs::write(root.join(".git/MERGE_HEAD"), "").unwrap();
    let doctor = || run(&a.home, &a.root(), &["doctor"])["data"].clone();
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    b.start_with(&flags);
    let up = run(&b.home, &root, &["up", "--synthetic"]);
    assert_eq!(up["data"]["start_warning"], Value::Null, "{up}");

    let first = doctor();
    let start = &first["copy_starts"][0];
    assert_eq!(start["machine"], "machine_spare", "{first}");
    assert_eq!(start["name"], "spare.local");
    assert_eq!(start["stopped"], false);
    assert_eq!(first["copies"], json!([]), "it left no note");
    let said = named(&first, "copy start");
    assert_eq!(said.len(), 1, "{said:?}");
    let build = start["build"].as_str().unwrap();
    assert!(build.starts_with("ouro-v2 "));
    for part in [
        "spare.local",
        build,
        "started ",
        "last heard from ",
        "ouro-v2 down",
    ] {
        assert!(said[0].contains(part), "{part}: {said:?}");
    }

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
    let problem = local["sync"]["problem"].as_str().unwrap();
    assert!(problem.contains("MERGE_HEAD"), "{problem}");
    assert!(!root.join("state/copies.key").exists());

    let raw = bare(
        &remote,
        &["for-each-ref", "--format=%(contents)", "refs/ouro/starts/"],
        "",
    );
    let record: Value = serde_json::from_str(&raw).unwrap();
    let mut held: Vec<_> = record.as_object().unwrap().keys().collect();
    held.sort();
    assert_eq!(
        held,
        [
            "build",
            "last_seen_ms",
            "machine",
            "name",
            "started_ms",
            "stopped"
        ]
    );
    let oid = start["observation"].as_str().unwrap();
    assert_eq!(
        run(&a.home, &a.root(), &["down", "--confirm-gone", oid])["ok"],
        false,
        "it was heard from just now"
    );

    let down = run(&b.home, &root, &["down"]);
    assert_eq!(down["data"]["stop_warning"], Value::Null, "{down}");
    assert!(b.daemon.take().unwrap().wait().unwrap().success());
    let stopped = doctor();
    assert_eq!(stopped["copy_starts"][0]["stopped"], true, "{stopped}");
    assert!(named(&stopped, "copy start").is_empty());

    b.start_with(&flags);
    run(&b.home, &root, &["up", "--synthetic"]);
    let returned = doctor();
    let starts = returned["copy_starts"].as_array().unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["stopped"], false);
    assert!(starts[0]["started_ms"].as_u64() > start["started_ms"].as_u64());
    assert_eq!(run(&b.home, &root, &["down"])["ok"], true);
    assert!(b.daemon.take().unwrap().wait().unwrap().success());
}

#[test]
fn a_copy_the_remote_refuses_or_never_hears_says_so_and_still_answers() {
    for (fault, why) in [
        ("ssh.readonly", "Write access to repository not granted"),
        ("ssh.down", "Connection refused"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let remote = private_remote(dir.path());
        let mut b = Machine::with_key(dir.path(), "isolated", "isolated", false);
        over_ssh(dir.path(), &b);
        let fault = dir.path().join(fault);
        std::fs::write(&fault, "").unwrap();
        b.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
        let up = run(&b.home, &b.root(), &["up", "--synthetic"]);
        assert_eq!(up["ok"], true);
        let warning = up["data"]["start_warning"].as_str().unwrap();
        assert!(warning.contains(why), "{warning}");
        assert!(up["summary"].as_str().unwrap().contains(warning));
        let client = ControlClient::from_descriptor(&read_descriptor(&b.root()).unwrap());
        let answer = client
            .post_message("desk", &json!({"message":"hello"}))
            .unwrap();
        assert_eq!(answer["text"], "synthetic reply: hello");
        let here = run(&b.home, &b.root(), &["doctor"])["data"].clone();
        assert!(named(&here, "local copy")[0].contains(why), "{here}");

        let down = run(&b.home, &b.root(), &["down"]);
        assert_eq!(down["ok"], true);
        let unsaid = down["data"]["stop_warning"].as_str().unwrap();
        assert!(unsaid.contains(why), "{unsaid}");
        assert!(b.daemon.take().unwrap().wait().unwrap().success());

        // With the remote back, another `down` says the stop there too.
        std::fs::remove_file(&fault).unwrap();
        let again = run(&b.home, &b.root(), &["down"]);
        assert_eq!(again["data"]["stop_warning"], Value::Null, "{again}");
        let there = bare(
            &remote,
            &["for-each-ref", "--format=%(contents)", "refs/ouro/starts/"],
            "",
        );
        let record: Value = serde_json::from_str(&there).unwrap();
        assert_eq!(record["stopped"], true);
    }
}

#[test]
fn doctor_gives_the_remote_s_own_words_for_a_note_it_refuses_until_it_takes_one() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let hook = private_remote(dir.path()).join("hooks/pre-receive");
    // It takes all but the notes, so a push of the bundle works.
    let refuses = "#!/bin/sh\nwhile read -r _ _ ref; do\n  case \"$ref\" in refs/ouro/copies/*)\n    echo 'Notes are not welcome here.'\n    exit 1 ;;\n  esac\ndone\n";
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, refuses).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = Machine::new(dir.path(), "desk", "desk");
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    let copies = |a: &Machine| {
        let report = run(&a.home, &a.root(), &["doctor"])["data"].clone();
        let lines = report["lines"].as_array().unwrap();
        let line = lines.iter().find(|l| l["area"] == "copies").unwrap();
        let since = report["local_copies"][0]["failed_since_ms"].as_u64();
        (line.clone(), since)
    };
    let refused = |a: &Machine, words: &str| {
        wait_for("the refusal in doctor", Duration::from_secs(150), || {
            let (line, since) = copies(a);
            let says = line["says"].as_str().unwrap();
            says.contains(words).then(|| (line.clone(), since.unwrap()))
        })
    };
    let logged = |a: &Machine, what: &str| {
        let log = std::fs::read_to_string(a.home.join("daemon.log")).unwrap();
        log.lines().filter(|l| l.contains(what)).count()
    };

    a.start_with(&flags);
    let (line, since) = refused(&a, "Notes are not welcome here");
    assert_eq!(line["problem"], "copy_not_heard", "{line}");
    assert_eq!(line["ok"], false);
    assert!(line["says"].as_str().unwrap().contains(" since 20"));
    let fix = line["fix"].as_str().unwrap();
    assert!(fix.contains("refs/ouro/copies/*"), "{fix}");
    assert!(!fix.contains("ouro-v2 up"), "it runs: {fix}");

    // Another start, after a crash or a plain stop: this daemon's own reason, and the first time.
    let crash = |a: &mut Machine| {
        let mut daemon = a.daemon.take().unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    };
    let stop = |a: &mut Machine| {
        assert_eq!(run(&a.home, &a.root(), &["down"])["ok"], true);
        assert!(a.daemon.take().unwrap().wait().unwrap().success());
    };
    for (words, end) in [
        ("Not today.", &crash as &dyn Fn(&mut Machine)),
        ("Never.", &stop as &dyn Fn(&mut Machine)),
    ] {
        end(&mut a);
        std::fs::write(&hook, refuses.replace("Notes are not welcome here.", words)).unwrap();
        a.start_with(&flags);
        assert_eq!(refused(&a, words).1, since);
        assert_eq!(logged(&a, "notes_failing"), 1);
        assert_eq!(logged(&a, "notes_working_again"), 0);
    }

    // Then it mends by itself, at the next try of a copy on its own, a minute on.
    std::fs::remove_file(&hook).unwrap();
    wait_for("a note that goes out", Duration::from_secs(150), || {
        let (line, since) = copies(&a);
        let says = line["says"].as_str().unwrap();
        (since.is_none() && says.starts_with("desk.local (here): alive")).then_some(())
    });
    assert_eq!(logged(&a, "notes_failing"), 1);
    assert_eq!(logged(&a, "notes_working_again"), 1);
}

#[test]
fn advice_on_failing_notes_fits_whether_the_copy_runs() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    std::fs::rename(&remote, dir.path().join("away")).unwrap();
    let mut a = Machine::new(dir.path(), "desk", "desk");
    let sibling = a.home.join("usual.ouro");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::copy(a.root().join("agent.json"), sibling.join("agent.json")).unwrap();
    a.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let (home, root) = (a.home.clone(), a.root());
    let pid = a.daemon.as_ref().unwrap().id().to_string();
    let line = |bundle: &Path, area: &str| {
        let report = run(&home, bundle, &["doctor"])["data"].clone();
        let mut lines = report["lines"].as_array().unwrap().iter();
        lines.find(|l| l["area"] == area).cloned()
    };
    let fix = |line: &Value| line["fix"].as_str().unwrap_or_default().to_string();
    let signal = |what: &str| {
        let told = Command::new("kill").args([what, &pid]).status();
        assert!(told.unwrap().success());
    };
    wait_for("the sibling's advice", Duration::from_secs(30), || {
        let line = line(&sibling, "local copy")?;
        fix(&line).contains("refs/ouro/copies/*").then_some(())
    });

    // Frozen: it runs and can't answer.
    signal("-STOP");
    let own = line(&root, "copies").unwrap();
    signal("-CONT");
    let says = own["says"].as_str().unwrap();
    assert!(says.contains("daemon runs but didn't answer"), "{own}");
    assert!(says.contains("can't publish its note"), "{own}");
    assert!(!fix(&own).contains("ouro-v2 up"), "{own}");

    let mut daemon = a.daemon.take().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let dead = line(&sibling, "local copy").unwrap();
    assert!(
        fix(&dead).starts_with("start it with `ouro-v2 up --bundle"),
        "{dead}"
    );
}

#[test]
fn a_copy_that_can_t_keep_a_record_logs_why_its_notes_fail_once() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    std::fs::rename(&remote, dir.path().join("away")).unwrap();
    let mut a = Machine::new(dir.path(), "desk", "desk");
    std::fs::write(a.home.join(".ouro-cli/copies"), "").unwrap();
    a.start_with(&["--synthetic", "--sense-socket", "state/test.sock"]);
    let failing = || {
        let log = std::fs::read_to_string(a.home.join("daemon.log")).unwrap();
        let lines = log.lines().filter(|l| l.contains("notes_failing"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    wait_for("the log says why", Duration::from_secs(30), || {
        failing()
            .first()
            .map(|l| assert!(l.contains("remote.git"), "{l}"))
    });
    // Long enough for the daemon to look at it many times.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(failing().len(), 1);
}

#[test]
fn notes_switched_off_after_a_refusal_are_not_called_working() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    std::fs::rename(&remote, dir.path().join("away")).unwrap();
    let mut a = Machine::new(dir.path(), "desk", "desk");
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    a.start_with(&flags);
    let own = |a: &Machine| run(&a.home, &a.root(), &["doctor"])["data"]["local_copies"][0].clone();
    let failing = |a: &Machine| own(a)["note_problem"].is_string().then_some(());
    wait_for("the failure", Duration::from_secs(30), || failing(&a));
    let mut daemon = a.daemon.take().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    // Nothing runs, so nothing sends its next note by itself.
    let down = run(&a.home, &a.root(), &["doctor"])["data"].clone();
    let lines = down["lines"].as_array().unwrap();
    let line = lines.iter().find(|l| l["area"] == "copies").unwrap();
    let fix = line["fix"].as_str().unwrap();
    assert!(fix.starts_with("start it with `ouro-v2 up"), "{line}");

    let agent = a.root().join("agent.json");
    let text = std::fs::read_to_string(&agent).unwrap();
    let mut agent_json: Value = serde_json::from_str(&text).unwrap();
    agent_json["sync"]["enabled"] = json!(false);
    std::fs::write(&agent, agent_json.to_string()).unwrap();
    a.start_with(&flags);
    wait_for("the failure to clear", Duration::from_secs(30), || {
        own(&a)["note_problem"].is_null().then_some(())
    });
    let log = std::fs::read_to_string(a.home.join("daemon.log")).unwrap();
    assert!(log.contains("notes_failing"), "{log}");
    assert!(!log.contains("notes_working_again"), "{log}");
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
        let tree = bare(&remote, &["mktree"], "");
        let commit = bare(
            &remote,
            &["commit-tree", &tree, "-F", "-"],
            &value.to_string(),
        );
        bare(&remote, &["update-ref", reference, &commit], "");
        commit
    };
    let oid = put(reference, &value);
    let first = doctor();
    assert_eq!(first["copy_starts"][0]["silent"], true, "{first}");
    assert!(named(&first, "copy start")[0].contains(&format!("--confirm-gone {oid}")));
    let away = dir.path().join("away.git");
    std::fs::rename(&remote, &away).unwrap();
    let offline = doctor();
    assert_eq!(offline["copy_starts"], first["copy_starts"]);
    assert!(offline["starts_error"].is_string());
    std::fs::rename(&away, &remote).unwrap();
    let said = run(&a.home, &a.root(), &["down", "--confirm-gone", &oid]);
    assert_eq!(said["ok"], true, "{said}");
    assert_eq!(bare(&remote, &["rev-parse", reference], ""), oid);
    let reported = doctor();
    let gone = &reported["copy_starts"][0]["reported_gone"];
    assert_eq!(gone["by"], "machine_observer");
    assert_eq!(gone["name"], "observer.local");
    assert!(gone["at_ms"].is_u64());
    assert!(named(&reported, "copy start").is_empty());
    value["last_seen_ms"] = json!(3000);
    // What a later build adds is no reason to lose sight of the copy.
    value["later"] = json!("field");
    put(reference, &value);
    let back = doctor();
    assert!(back["copy_starts"][0]["reported_gone"].is_null());
    assert_eq!(named(&back, "copy start").len(), 1);
    let stale = run(&a.home, &a.root(), &["down", "--confirm-gone", &oid]);
    assert_eq!(stale["ok"], false);
    value["name"] = json!("`rm`\u{1b}");
    put("refs/ouro/starts/machine_elsewhere/bad", &value);
    let invalid = doctor();
    assert!(invalid["starts_error"].is_string());
    assert_eq!(invalid["copy_starts"].as_array().unwrap().len(), 1);
    assert_eq!(invalid["copies"], json!([]));
}

#[test]
fn a_copy_whose_record_can_t_be_kept_or_is_damaged_still_starts_and_answers() {
    let dir = tempfile::tempdir().unwrap();
    private_remote(dir.path());
    let mut b = Machine::with_key(dir.path(), "odd", "odd", false);
    let root = b.root();
    let copies = b.home.join(".ouro-cli/copies");
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    let answers = || {
        let client = ControlClient::from_descriptor(&read_descriptor(&root).unwrap());
        let said = client.post_message("desk", &json!({"message":"hello"}));
        assert_eq!(said.unwrap()["text"], "synthetic reply: hello");
    };

    // A file where the folder of records goes.
    std::fs::write(&copies, "").unwrap();
    b.start_with(&flags);
    let up = run(&b.home, &root, &["up", "--synthetic"]);
    assert_eq!(up["ok"], true, "{up}");
    let warning = up["data"]["start_warning"].as_str().unwrap();
    assert!(warning.contains("couldn't keep a record"), "{warning}");
    answers();
    run(&b.home, &root, &["down"]);
    b.daemon.take().unwrap().wait().unwrap();
    std::fs::remove_file(&copies).unwrap();

    // Its last start or stop left a damaged record.
    b.start_with(&flags);
    assert_eq!(run(&b.home, &root, &["down"])["ok"], true);
    b.daemon.take().unwrap().wait().unwrap();
    let records = std::fs::read_dir(&copies).unwrap().flatten();
    let path = records
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let record = std::fs::read_to_string(&path).unwrap();
    // The last also says that a test copy was in this folder before.
    let mut test: Value = serde_json::from_str(&record).unwrap();
    test["test_copy"] = json!(true);
    for (was, stop) in [
        (record.as_str(), "[]"),
        ("{", "{"),
        (&test.to_string(), "[]"),
    ] {
        std::fs::write(&path, was).unwrap();
        std::fs::write(path.with_extension("stopped"), stop).unwrap();
        b.start_with(&flags);
        let up = run(&b.home, &root, &["up", "--synthetic"]);
        assert_eq!(up["data"]["start_warning"], Value::Null, "{up}");
        answers();
        assert_eq!(run(&b.home, &root, &["down"])["ok"], true);
        b.daemon.take().unwrap().wait().unwrap();
    }
}

#[test]
fn a_signal_is_a_stop_too_and_a_moved_bundle_s_daemon_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let mut b = Machine::with_key(dir.path(), "signalled", "signalled", false);
    let root = b.root();
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    let stopped = || {
        let format = "--format=%(contents)";
        let there = bare(&remote, &["for-each-ref", format, "refs/ouro/starts/"], "");
        serde_json::from_str::<Value>(&there).unwrap()["stopped"].clone()
    };
    b.start_with(&flags);
    let up = run(&b.home, &root, &["up", "--synthetic"]);
    assert_eq!(up["data"]["start_warning"], Value::Null, "{up}");
    assert_eq!(stopped(), false);
    let mut daemon = b.daemon.take().unwrap();
    let told = Command::new("kill").arg(daemon.id().to_string()).status();
    assert!(told.unwrap().success());
    daemon.wait().unwrap();
    assert_eq!(stopped(), true);

    b.start_with(&flags);
    let copied = b.home.join("AgentBundles/copied/twin.ouro");
    for file in ["agent.json", "psyche/SOUL.md", "state/daemon.json"] {
        std::fs::create_dir_all(copied.join(file).parent().unwrap()).unwrap();
        std::fs::copy(root.join(file), copied.join(file)).unwrap();
    }
    let moved = b.home.join("AgentBundles/moved");
    std::fs::create_dir(&moved).unwrap();
    let moved = moved.join("twin.ouro");
    std::fs::rename(&root, &moved).unwrap();
    let other = run(&b.home, &copied, &["down"]);
    assert_eq!(other["error"]["code"], "stop_failed", "{other}");
    let down = run(&b.home, &moved, &["down"]);
    assert_eq!(down["ok"], true, "{down}");
    b.daemon.take().unwrap().wait().unwrap();
}

#[test]
fn an_up_waits_for_a_signalled_daemon_to_end_and_starts_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let remote = private_remote(dir.path());
    let mut b = Machine::with_key(dir.path(), "leaving", "leaving", false);
    let root = b.root();
    over_ssh(dir.path(), &b);
    let flags = ["--synthetic", "--sense-socket", "state/test.sock"];
    b.start_with(&flags);
    let up = run(&b.home, &root, &["up", "--synthetic"]);
    assert_eq!(up["data"]["start_warning"], Value::Null, "{up}");
    let old = read_descriptor(&root).unwrap();

    let slow = dir.path().join("ssh.slow");
    std::fs::write(&slow, "").unwrap();
    let mut leaving = b.daemon.take().unwrap();
    let told = Command::new("kill").arg(old.pid.to_string()).status();
    assert!(told.unwrap().success());
    wait_for("it says it is stopping", Duration::from_secs(10), || {
        let health = ControlClient::from_descriptor(&old).health().ok()?;
        (health["stopping"] == true).then_some(())
    });
    std::fs::remove_file(&slow).unwrap();
    b.start_with(&flags);
    assert!(leaving.try_wait().unwrap().is_some(), "both ran at once");

    let up = run(&b.home, &root, &["up", "--synthetic"]);
    assert_eq!(up["data"]["start_warning"], Value::Null, "{up}");
    let format = "--format=%(contents)";
    let there = bare(&remote, &["for-each-ref", format, "refs/ouro/starts/"], "");
    let there: Value = serde_json::from_str(&there).unwrap();
    assert_eq!(there["stopped"], false, "{there}");
    assert!(there["started_ms"].as_u64().unwrap() > old.started_at_ms);
    assert_ne!(read_descriptor(&root).unwrap().pid, old.pid);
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
        Duration::from_secs(60),
        || {
            let data = doctor();
            // It reads before it publishes: the missing remote can be the reason at first, and
            // that read alone may take git's 20 seconds.
            data["local_copies"][0]["note_problem"]
                .as_str()
                .is_some_and(|why| why.contains("no key"))
                .then_some(data)
        },
    );
    let record = &first["local_copies"][0];
    assert!(record["failed_since_ms"].is_u64());
    assert_eq!(record["machine"], "machine_desk");
    assert_eq!(record["name"], "desk.local");
    assert!(record["build"].as_str().unwrap().contains("ouro-v2"));
    assert_eq!(record["silent"], false);
    assert_eq!(record["test_copy"], false);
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
    // A mark is no proof of what a daemon that already runs does.
    #[cfg(unix)]
    {
        std::fs::write(sibling.join("state/test-copy"), "").unwrap();
        let status = run(&home, &sibling, &["status"]);
        assert_eq!(status["error"]["code"], "test_copy_unconfirmed");
        assert!(doctor()["test_copy_unconfirmed"].is_string());
    }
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
    assert_eq!(
        back["local_copies"][0]["pid"],
        copy.daemon.as_ref().unwrap().id()
    );
    assert!(back["local_copies"][0]["stopped_ms"].is_null());
    assert_eq!(run(&home, &root, &["down"])["ok"], true);
    assert!(copy.daemon.take().unwrap().wait().unwrap().success());

    // An agent last run by a build that kept no start records.
    std::fs::remove_dir_all(home.join(".ouro-cli/copies")).unwrap();
    let notes = root.join("state/copies.git");
    if notes.exists() {
        std::fs::remove_dir_all(notes).unwrap();
    }
    assert_eq!(
        run(&home, &root, &["up", "--test-copy"])["error"]["code"],
        "test_copy"
    );
    assert!(!root.join("state/test-copy").exists());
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
    assert_eq!(client.status().unwrap()["can_answer"], false);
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
    for reaches_out in [
        &["undo-later", "true", "--what", "a setting"][..],
        &["undo-later", "keep"],
        &["mind"],
        &["restart"],
        &["doctor", "--probe"],
        &["doctor", "--fix"],
        &["doctor", "--tell", "test"],
        &["down", "--confirm-gone", "x"],
    ] {
        assert_eq!(
            ask(reaches_out)["error"]["code"],
            "test_copy",
            "{reaches_out:?}"
        );
    }
    assert!(bare(&remote, &["for-each-ref", "refs/ouro/"], "").is_empty());
    for path in [
        "state/sense.sock",
        "state/copies.git",
        "state/bundle-sync.json",
    ] {
        assert!(!root.join(path).exists(), "{path}");
    }
}

#[test]
fn a_test_copy_starts_and_starts_again_however_long_its_path_is() {
    let dir = tempfile::tempdir().unwrap();
    let world = dir.path().join("a-long-folder-name-".repeat(6));
    std::fs::create_dir(&world).unwrap();
    private_remote(&world);
    let mut copy = Machine::new(&world, "test", "test");
    let (home, root) = (copy.home.clone(), copy.root());
    for _again in 0..2 {
        copy.start_with(&["--test-copy"]);
        assert_eq!(run(&home, &root, &["down"])["ok"], true);
        assert!(copy.daemon.take().unwrap().wait().unwrap().success());
    }
}

#[test]
fn a_daemon_that_closed_its_port_but_has_not_ended_is_not_recorded_as_stopped() {
    use std::io::{Read, Write};

    let dir = tempfile::tempdir().unwrap();
    private_remote(dir.path());
    let mut copy = Machine::new(dir.path(), "busy", "busy");
    copy.start();
    let (home, root) = (copy.home.clone(), copy.root());
    // What `down` meets while such a daemon finishes a turn: its record names a port that nobody
    // listens on any more.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap().to_string();
    drop(closed);
    let record = root.join("state/daemon.json");
    let mut desc: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let health = json!({"ok": true, "pid": desc["pid"], "agent": desc["agent"], "bundle": root});
    desc["addr"] = json!(addr);

    let copies = || run(&home, &root, &["doctor"])["data"]["local_copies"][0].clone();
    for meets in [
        "a closed port",
        "no record",
        "a daemon that takes its record away first",
    ] {
        if meets.starts_with("a daemon") {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            desc["addr"] = json!(listener.local_addr().unwrap().to_string());
            let (record, health) = (record.clone(), health.to_string());
            std::thread::spawn(move || {
                loop {
                    let (mut asked, _) = listener.accept().unwrap();
                    let mut request = [0; 4096];
                    let n = asked.read(&mut request).unwrap();
                    let stop = request[..n].starts_with(b"POST /v1/actions/shutdown");
                    if stop {
                        std::fs::remove_file(&record).unwrap();
                    }
                    let length = health.len();
                    let reply =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{health}");
                    let _ = asked.write_all(reply.as_bytes());
                    if stop {
                        return;
                    }
                }
            });
        }
        if meets != "no record" {
            std::fs::write(&record, desc.to_string()).unwrap();
        }
        let down = run(&home, &root, &["down"]);
        assert_eq!(down["error"]["code"], "still_running", "{meets}: {down}");
        assert!(!record.exists(), "{meets}");
        assert!(copies()["stopped_ms"].is_null(), "{}", copies());
    }

    let mut child = copy.daemon.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(run(&home, &root, &["down"])["ok"], true);
    assert!(copies()["stopped_ms"].is_u64(), "{}", copies());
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
