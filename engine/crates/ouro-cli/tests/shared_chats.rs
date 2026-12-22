//! One agent on two machines, each a HOME of its own with a real daemon. `ssh` is a script that
//! runs the command in the other one's HOME.

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_ouro-v2");

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Machine {
    all: PathBuf,
    home: PathBuf,
}

impl Machine {
    fn new(all: &Path, name: &str, other: &str) -> Self {
        let home = all.join(name);
        let root = home.join("AgentBundles/twin.ouro");
        let lane = json!({"provider": "synthetic", "model": "m1"});
        write(
            &root.join("agent.json"),
            &json!({"name": "twin", "outward": lane, "inner": lane,
                    "senses": {"cli": {"enabled": true}}})
            .to_string(),
        );
        write(&root.join("psyche/SOUL.md"), "I answer.");
        write(
            &home.join(".ouro-cli/fleet.json"),
            &json!({"agents": [{"agent": "twin"}, {"agent": "twin", "ssh": other, "ouro_v2": BINARY}]})
                .to_string(),
        );
        Self {
            all: all.to_path_buf(),
            home,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BINARY);
        let path = std::env::var("PATH").unwrap();
        command
            .args(args)
            .arg("--bundle")
            .arg(self.home.join("AgentBundles/twin.ouro"))
            .env("HOME", &self.home)
            .env("PATH", format!("{}:{path}", self.all.join("bin").display()))
            .env_remove("OURO_AGENT_HOME");
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.command(args).arg("--json").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(text.trim())
            .unwrap_or_else(|e| panic!("{e}: {text}{}", String::from_utf8_lossy(&out.stderr)))
    }

    fn say(&self, message: &str) {
        let said = self.json(&[
            "run-turn",
            "--synthetic",
            "--session",
            "chat",
            "--message",
            message,
        ]);
        assert_eq!(said["ok"], true, "{said}");
    }

    /// What was asked in the chat, in order.
    fn asked(&self) -> Vec<String> {
        let given = self.json(&["sessions", "give"]);
        let sessions = given["data"]["sessions"].as_array().unwrap().clone();
        let chat = sessions.iter().find(|s| s["session"] == "chat");
        let messages = chat.and_then(|c| c["messages"].as_array().cloned());
        let user = messages.unwrap_or_default().into_iter();
        user.map(|mut m| m["message"].take())
            .filter(|m| m["role"] == "user")
            .map(|m| {
                m["content"].as_array().unwrap().last().unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .into()
            })
            .collect()
    }

    fn up(&self) -> Up {
        let mut command = self.command(&["up", "--foreground", "--synthetic"]);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        Up(command.spawn().unwrap())
    }
}

struct Up(Child);

impl Drop for Up {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits until every machine has been asked just this.
fn until(machines: &[&Machine], what: &[&str]) {
    let began = Instant::now();
    while machines.iter().any(|m| m.asked() != what) {
        let had = || {
            let one = |m: &&Machine| {
                let heard = m.home.join("AgentBundles/twin.ouro/state/histories.json");
                (m.asked(), std::fs::read_to_string(heard))
            };
            machines.iter().map(one).collect::<Vec<_>>()
        };
        assert!(
            began.elapsed() < Duration::from_secs(90),
            "waited for {what:?}: {:#?}",
            had()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_chat_goes_on_on_another_machine_and_both_end_up_with_all_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let all = dir.path();
    let ssh = all.join("bin/ssh");
    // Its last two arguments are the host and the command.
    write(
        &ssh,
        &format!(
            "#!/bin/sh\nwhile [ $# -gt 2 ]; do shift; done\n[ -e '{0}/down' ] && {{ echo 'no route' >&2; exit 255; }}\nHOME='{0}'/$1 exec sh -c \"$2\"\n",
            all.display()
        ),
    );
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (one, two) = (
        Machine::new(all, "one", "two"),
        Machine::new(all, "two", "one"),
    );

    one.say("first");
    one.say("second");
    let here = two.up();
    until(&[&two], &["first", "second"]);
    drop(here);

    // Apart, both go on.
    write(&all.join("down"), "");
    one.say("on one");
    two.say("on two");
    std::fs::remove_file(all.join("down")).unwrap();
    let both = ["first", "second", "on one", "on two"];
    let _up = (one.up(), two.up());
    until(&[&one, &two], &both);

    let doctor = two.json(&["doctor"]);
    assert_eq!(
        doctor["data"]["conversations"][0]["host"], "one",
        "{doctor}"
    );
    assert_eq!(doctor["data"]["conversations"][0]["ok"], true, "{doctor}");
}
