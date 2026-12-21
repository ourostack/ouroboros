//! One agent on two machines, end to end: real `ouro-v2` processes, a real git remote and real
//! rsync. Each "machine" is a home folder, and `ssh` is a script that runs the command there.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const OURO: &str = env!("CARGO_BIN_EXE_ouro-v2");

struct World {
    dir: tempfile::TempDir,
    daemons: Vec<Child>,
}

impl Drop for World {
    fn drop(&mut self) {
        for d in &mut self.daemons {
            let _ = d.kill();
            let _ = d.wait();
        }
        // The shells are gone, so nothing starts these again.
        for machine in ["mini", "studio"] {
            if let Ok(pid) = fs::read_to_string(self.dir.path().join(machine).join("pid")) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).output();
            }
        }
    }
}

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .arg("-ec")
        .arg(script)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl World {
    /// Two machines, `mini` with the agent and `studio` with nothing, and a bare git remote.
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("l")
            .tempdir_in("/tmp")
            .unwrap();
        let world = Self {
            dir,
            daemons: vec![],
        };
        let root = world.dir.path();
        fs::create_dir_all(root.join("bin")).unwrap();
        // ssh -o A -o B ... host command...
        fs::write(
            root.join("bin/ssh"),
            format!(
                "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\n[ \"$1\" = -l ] && shift 2\nhost=$1; shift\n[ -e {0}/$host/down ] && {{ echo \"ssh: $host is down\" >&2; exit 255; }}\nexport HOME={0}/$host; cd \"$HOME\" || exit 255; exec sh -c \"$*\"\n",
                root.display()
            ),
        )
        .unwrap();
        fs::set_permissions(root.join("bin/ssh"), fs::Permissions::from_mode(0o755)).unwrap();
        for (name, id) in [("mini", "machine_1"), ("studio", "machine_2")] {
            let home = root.join(name);
            fs::create_dir_all(home.join(".ouro-cli")).unwrap();
            fs::create_dir_all(home.join(".local/bin")).unwrap();
            std::os::unix::fs::symlink(OURO, home.join(".local/bin/ouro-v2")).unwrap();
            fs::write(
                home.join(".ouro-cli/machine.json"),
                json!({"machineId": id}).to_string(),
            )
            .unwrap();
        }
        let bundle = world.bundle("mini");
        fs::create_dir_all(bundle.join("psyche")).unwrap();
        fs::write(bundle.join("psyche/SOUL.md"), "A test agent.\n").unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        fs::write(
            bundle.join("agent.json"),
            json!({"name": "twin", "outward": lane, "inner": lane,
                "senses": {"cli": {"enabled": true}, "teams": {"enabled": true}},
                "presence": {"owners": {"habits": "machine_1"}, "takeoverSeconds": 3, "handbackSeconds": 2}})
            .to_string(),
        )
        .unwrap();
        sh(
            root,
            &format!(
                "git init -q --bare remote.git; cd {}; git init -q; git add psyche agent.json; git -c user.name=t -c user.email=t@t commit -qm start; git remote add origin {}/remote.git",
                bundle.display(),
                root.display()
            ),
        );
        world
    }

    /// The agent on mini, with studio joined and level.
    fn pair() -> Self {
        let mut w = Self::new();
        w.start("mini");
        w.wait("the agent on mini", || {
        let bundle = w.bundle("mini");
        w.call("mini", &["status", "--bundle", bundle.to_str().unwrap()])["data"]["daemon_running"]
            == json!(true)
    });

        // The new machine reads what it needs from the old one, and says what it can't serve.
        let joined = w.call(
            "studio",
            &[
                "lease",
                "join",
                "--agent",
                "twin",
                "--from",
                "mini",
                "--as",
                "studio",
                "--no-service",
            ],
        );
        assert_eq!(joined["state"], "done", "{joined}");
        assert!(joined["data"]["cannot"]["teams"].is_string(), "{joined}");
        assert!(
            !fs::read_to_string(w.bundle("mini").join("agent.json"))
                .unwrap()
                .contains("owners")
        );

        w.wait("mini holding the lease", || w.holds("mini"));
        w.start("studio");
        w.wait("the first copy", || w.standby_ready());
        w
    }

    fn bundle(&self, machine: &str) -> PathBuf {
        self.dir.path().join(machine).join("AgentBundles/twin.ouro")
    }

    fn ouro(&self, machine: &str, args: &[&str]) -> Command {
        let path = format!(
            "{}/bin:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        let mut c = Command::new(OURO);
        c.args(args)
            .env("HOME", self.dir.path().join(machine))
            .env("PATH", path)
            .env_remove("OURO_AGENT_HOME");
        c
    }

    fn call(&self, machine: &str, args: &[&str]) -> Value {
        let out = self.ouro(machine, args).arg("--json").output().unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stderr)))
    }

    /// `up --foreground` under a loop that restarts it, as launchd does.
    fn start(&mut self, machine: &str) {
        let log = fs::File::create(self.dir.path().join(format!("{machine}.log"))).unwrap();
        let up = self.ouro(machine, &[]);
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!(
                "trap 'kill $p; exit' TERM; while :; do {OURO} up --foreground --synthetic --bundle {} & p=$!; echo $p > {}/pid; wait $p; sleep 0.2; done",
                self.bundle(machine).display(),
                self.dir.path().join(machine).display()
            ))
            .envs(up.get_envs().filter_map(|(k, v)| Some((k, v?))))
            .stdout(Stdio::null())
            .stderr(log);

        self.daemons.push(c.spawn().unwrap());
    }

    /// Pulls the plug: the restarter, the daemon and ssh all go at once.
    fn plug_out(&mut self, machine: &str, index: usize) {
        fs::write(self.dir.path().join(machine).join("down"), "").unwrap();
        self.daemons[index].kill().unwrap();
        self.daemons[index].wait().unwrap();
        sh(self.dir.path(), &format!("kill -9 $(cat {machine}/pid)"));
    }

    /// Whether `studio` could take over from `mini` now.
    fn standby_ready(&self) -> bool {
        self.call("mini", &["lease", "--agent", "twin"])["data"]["machines"][1]["ready"]
            == json!(true)
    }

    fn holds(&self, machine: &str) -> bool {
        fs::read_to_string(self.bundle(machine).join("state/lease.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|r| r["holder"] == json!(true))
            && self.call(
                machine,
                &["status", "--bundle", self.bundle(machine).to_str().unwrap()],
            )["data"]["daemon_running"]
                == json!(true)
    }

    fn wait(&self, what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > Duration::from_secs(120) {
                let log = |m: &str| {
                    fs::read_to_string(self.dir.path().join(format!("{m}.log"))).unwrap_or_default()
                };
                panic!(
                    "{what} never came\nmini:\n{}\nstudio:\n{}",
                    log("mini"),
                    log("studio")
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn remember(&self, machine: &str, fact: &str) {
        let v = self.call(
            machine,
            &[
                "run-turn",
                "--message",
                fact,
                "--session",
                fact,
                "--agent",
                "twin",
                "--synthetic",
            ],
        );
        assert_eq!(v["state"], "done", "{v}");
    }

    fn knows(&self, machine: &str, fact: &str) -> bool {
        self.call(
            machine,
            &[
                "sessions",
                "--bundle",
                self.bundle(machine).to_str().unwrap(),
            ],
        )["data"]
            .to_string()
            .contains(fact)
    }
}

#[test]
fn a_standby_takes_over_with_current_memory_and_hands_back() {
    let mut w = World::pair();

    // While mini runs, studio stands by: it has no daemon and refuses to speak as the agent.
    w.remember("mini", "tangerine");
    w.wait("the copy to have the new fact", || {
        w.knows("studio", "tangerine")
    });
    w.wait("the whole copy to be level", || w.standby_ready());
    assert!(!w.holds("studio"));
    let refused = w.call(
        "studio",
        &["run-turn", "--message", "hello", "--agent", "twin"],
    );
    assert_eq!(refused["error"]["code"], "standby", "{refused}");

    // mini goes dark. studio takes over with what mini knew, without the sense it can't serve.
    w.plug_out("mini", 0);
    w.wait("studio to take over", || w.holds("studio"));
    assert!(w.knows("studio", "tangerine"));
    w.remember("studio", "persimmon");
    // Written on mini and never sent.
    fs::write(w.bundle("mini").join("unsent.md"), "tamarind").unwrap();
    let shown = w.call("studio", &["lease", "--agent", "twin"]);
    assert_eq!(shown["data"]["runs_on"], "studio", "{shown}");

    // mini comes back, stands by, catches up and takes the agent home. Nothing is lost.
    fs::remove_file(w.dir.path().join("mini/down")).unwrap();
    w.start("mini");
    w.wait("mini to take the agent back", || w.holds("mini"));
    assert!(!w.holds("studio"));
    assert!(w.knows("mini", "tangerine") && w.knows("mini", "persimmon"));
    // What it had when the plug was pulled is kept, under the handover it served.
    sh(
        &w.bundle("mini"),
        "ls state/superseded/000001/state/ouro.db state/superseded/000001/unsent.md",
    );

    // And by hand.
    w.wait("studio's copy", || w.standby_ready());
    let moved = w.call("mini", &["lease", "move", "studio", "--agent", "twin"]);
    assert_eq!(moved["postcondition"]["holds"], json!(true), "{moved}");
}

#[test]
fn a_standby_that_cannot_copy_leaves_a_healthy_holder_alone() {
    let w = World::pair();
    // The backup on mini fails: `rm -f` does not remove a folder.
    let blocked = w.bundle("mini").join("state/replica.db");
    let _ = fs::remove_file(&blocked);
    fs::create_dir_all(blocked.join("x")).unwrap();
    w.wait("studio to say it can't copy", || {
        fs::read_to_string(w.bundle("studio").join("state/lease.json"))
            .is_ok_and(|t| t.contains("can't pull from mini"))
    });
    std::thread::sleep(Duration::from_secs(8));
    assert!(w.holds("mini") && !w.holds("studio"));
}

#[test]
fn the_last_holder_takes_the_agent_back_when_the_next_one_never_starts() {
    let mut w = World::pair();
    w.plug_out("studio", 1);
    fs::remove_file(w.dir.path().join("studio/down")).unwrap();
    let mut moving = w
        .ouro(
            "mini",
            &["lease", "move", "studio", "--agent", "twin", "--json"],
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    w.wait("mini to stop", || !w.holds("mini"));
    w.wait("mini to take the agent back", || w.holds("mini"));
    let _ = moving.kill();
    let _ = moving.wait();
}

#[test]
fn two_machines_never_both_start_when_the_lease_cannot_be_read() {
    let mut w = World::pair();
    w.plug_out("mini", 0);
    w.wait("studio to take over", || w.holds("studio"));
    w.plug_out("studio", 1);

    // Power comes back everywhere, the git remote does not.
    let remote = w.dir.path().join("remote.git");
    fs::rename(&remote, w.dir.path().join("away.git")).unwrap();
    for m in ["mini", "studio"] {
        fs::remove_file(w.dir.path().join(m).join("down")).unwrap();
        w.start(m);
    }
    w.wait("the last holder to go on", || w.holds("studio"));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!w.holds("mini"));

    // And a roster cut down to one machine does not start a second copy either.
    w.plug_out("mini", 2);
    fs::rename(w.dir.path().join("away.git"), &remote).unwrap();
    fs::remove_file(w.dir.path().join("mini/down")).unwrap();
    let path = w.bundle("mini").join("agent.json");
    let mut agent: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    agent["presence"] = json!({});
    fs::write(&path, agent.to_string()).unwrap();
    w.start("mini");
    std::thread::sleep(Duration::from_secs(4));
    assert!(!w.holds("mini") && w.holds("studio"));
}

#[test]
fn a_holder_that_cannot_start_again_is_replaced() {
    let mut w = World::pair();
    // Something is in the way of its socket: every start fails, and launchd starts it again.
    w.plug_out("mini", 0);
    let socket = w.bundle("mini").join("state/sense.sock");
    let _ = fs::remove_file(&socket);
    fs::create_dir_all(socket.join("x")).unwrap();
    fs::remove_file(w.dir.path().join("mini/down")).unwrap();
    w.start("mini");
    w.wait("studio to take over", || w.holds("studio"));
}

#[test]
fn a_hung_holder_is_ended_before_the_next_one_starts() {
    let w = World::pair();
    let pid = fs::read_to_string(w.dir.path().join("mini/pid")).unwrap();
    let pid = pid.trim();
    sh(w.dir.path(), &format!("kill -STOP {pid}"));
    w.wait("studio to take over", || w.holds("studio"));
    let alive = Command::new("kill").args(["-0", pid]).output().unwrap();
    assert!(!alive.status.success(), "mini's hung daemon is still there");
}

#[test]
fn taking_the_holder_off_the_roster_moves_the_agent_with_its_last_state() {
    let w = World::pair();
    let path = w.bundle("mini").join("agent.json");
    let mut agent: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let machines = agent["presence"]["machines"].as_array_mut().unwrap();
    machines.remove(0);
    fs::write(&path, agent.to_string()).unwrap();
    w.remember("mini", "quince");
    w.wait("studio to take the agent", || w.holds("studio"));
    assert!(!w.holds("mini") && w.knows("studio", "quince"));
}
