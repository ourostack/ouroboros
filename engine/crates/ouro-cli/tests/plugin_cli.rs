//! `ouro-v2 plugin install`, `list` and `remove` with the real program, a made-up agent and
//! plugins in git repositories in a throwaway home, where no Node program can be found.

use ouro_cli::{EXIT_DONE, EXIT_ERROR};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(tempfile::TempDir);

struct Ran {
    exit: i32,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }

    #[track_caller]
    fn refused(&self, code: &str) -> String {
        assert_eq!(self.exit, EXIT_ERROR, "{}{}", self.out, self.err);
        let said = self.json()["error"].clone();
        assert_eq!(said["code"], code, "{said}");
        said["message"].as_str().unwrap().to_string()
    }
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

const AGENT: &str = "{\n  \"name\": \"ada\",\n  \"desk\": false,\n  \"outward\": {\"provider\": \"synthetic\", \"model\": \"synthetic-1\"},\n  \"inner\": {\"provider\": \"synthetic\", \"model\": \"synthetic-1\"}\n}\n";

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        let root = home.agent();
        write(&root.join("agent.json"), AGENT);
        write(&root.join("bundle-meta.json"), "{\"engine\": \"rust-v2\"}");
        write(&root.join("psyche/SOUL.md"), "Keep promises.");
        home
    }

    fn agent(&self) -> PathBuf {
        self.0.path().join("AgentBundles/ada.ouro")
    }

    fn run(&self, args: &[&str]) -> Ran {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        cmd.args(args)
            .args(["--agent", "ada"])
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .env("USERPROFILE", self.0.path())
            .env_remove("OURO_AGENT_HOME");
        #[cfg(unix)]
        cmd.env("PATH", "/usr/bin:/bin");
        let out = cmd.output().unwrap();
        Ran {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }

    fn git(&self, repo: &Path, args: &[&str]) {
        let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let out = Command::new("git")
            .args([&me[..], args].concat())
            .current_dir(repo)
            .env("HOME", self.0.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// A plugin called `name` with one skill, in a repository of its own; the repository.
    fn plugin(&self, name: &str, skill: &str) -> PathBuf {
        let repo = self.0.path().join("repos").join(name);
        let manifest = json!({"name": name, "version": "1.0.0", "description": "For a test."});
        write(
            &repo.join(".claude-plugin/plugin.json"),
            &manifest.to_string(),
        );
        write(
            &repo.join(format!("skills/{skill}/SKILL.md")),
            &format!("---\nname: {skill}\ndescription: Use when testing.\n---\nDo it.\n"),
        );
        self.git(&repo, &["init", "-q"]);
        self.commit(&repo);
        repo
    }

    fn commit(&self, repo: &Path) {
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-qm", "more"]);
    }

    fn install(&self, repo: &Path) -> Ran {
        self.run(&["plugin", "install", repo.to_str().unwrap(), "--json"])
    }

    fn lock(&self) -> String {
        std::fs::read_to_string(self.agent().join("plugins.lock.json")).unwrap_or_default()
    }
}

#[test]
fn a_plugin_goes_in_is_listed_and_comes_out_again() {
    let home = Home::new();
    let none = home.run(&["plugin", "list"]);
    assert_eq!(
        none.out, "No plugins enabled for agent 'ada'.\n",
        "{}",
        none.err
    );

    let repo = home.plugin("wit", "joke");
    let source = repo.to_str().unwrap();
    let installed = home.run(&["plugin", "install", source]);
    assert_eq!(
        installed.exit, EXIT_DONE,
        "{}{}",
        installed.out, installed.err
    );
    assert!(
        installed.out.starts_with("Plugin 'wit' installed at "),
        "{}",
        installed.out
    );
    let listed = home.run(&["plugin", "list"]).out;
    let head = format!("Plugins enabled for agent 'ada' (1):\n  - wit\n      from {source} at ");
    assert!(listed.starts_with(&head), "{listed}");
    assert!(!listed.contains("not in use"), "{listed}");
    // The agent itself has it, by what it reads of its bundle.
    let inspected = home.run(&["bundle", "inspect", "--json"]).out;
    assert!(inspected.contains("\"wit\""), "{inspected}");

    let again = home.install(&repo);
    assert_eq!(again.exit, EXIT_DONE, "{}", again.out);
    assert_eq!(again.json()["data"]["changed"], false);

    // A newer one doesn't replace it without being asked.
    write(&repo.join("more.md"), "new");
    home.commit(&repo);
    let (lock, newer) = (home.lock(), home.install(&repo));
    let said = newer.refused("plugin_already_installed");
    assert!(said.contains("plugin remove wit --agent ada"), "{said}");
    assert_eq!(home.lock(), lock);

    let removed = home.run(&["plugin", "remove", "wit"]);
    assert_eq!(removed.exit, EXIT_DONE, "{}{}", removed.out, removed.err);
    assert!(!home.agent().join("plugins/wit").exists());
    assert!(!home.lock().contains("wit"));
    home.run(&["plugin", "remove", "wit", "--json"])
        .refused("plugin_not_installed");
    let agent = std::fs::read_to_string(home.agent().join("agent.json")).unwrap();
    assert_eq!(agent, AGENT);
}

#[test]
fn one_the_agent_cannot_use_leaves_nothing_behind() {
    let home = Home::new();
    assert_eq!(home.install(&home.plugin("wit", "joke")).exit, EXIT_DONE);
    let lock = home.lock();
    // Two plugins with the same skill would take all plugins' skills from the agent.
    let clash = home.install(&home.plugin("humour", "joke"));
    clash.refused("plugin_invalid");
    let empty = home.0.path().join("repos/empty");
    write(&empty.join("README.md"), "No plugin.");
    home.git(&empty, &["init", "-q"]);
    home.commit(&empty);
    let said = home.install(&empty).refused("plugin_invalid");
    assert!(said.contains("no plugin manifest"), "{said}");
    assert_eq!(home.lock(), lock);
    let there: Vec<_> = std::fs::read_dir(home.agent().join("plugins"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(there, ["wit"]);
    assert_eq!(
        home.run(&["plugin", "list", "--json"]).json()["data"]["plugins"][0]["problem"],
        Value::Null
    );
}

#[test]
fn files_somebody_changed_are_kept_and_what_v1_wrote_can_go() {
    let home = Home::new();
    home.install(&home.plugin("wit", "joke"));
    let mine = home.agent().join("plugins/wit/mine.md");
    write(&mine, "my notes");
    let listed = home.run(&["plugin", "list"]).out;
    assert!(
        listed.contains("not in use: tree digest mismatch"),
        "{listed}"
    );
    let removed = home.run(&["plugin", "remove", "wit"]);
    assert_eq!(removed.exit, EXIT_DONE, "{}", removed.err);
    assert!(
        removed.out.contains("so they were left in"),
        "{}",
        removed.out
    );
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "my notes");

    let v1 = AGENT.replacen(
        "{\n",
        "{\n  \"plugins\": [{\"id\": \"old\", \"enabled\": true}],\n",
        1,
    );
    write(&home.agent().join("agent.json"), &v1);
    let listed = home.run(&["plugin", "list"]).out;
    assert!(
        listed.contains("  - old\n      from v1\n      not in use"),
        "{listed}"
    );
    assert_eq!(home.run(&["plugin", "remove", "old"]).exit, EXIT_DONE);
    let now = std::fs::read_to_string(home.agent().join("agent.json")).unwrap();
    assert_eq!(
        now,
        v1.replace("[{\"id\": \"old\", \"enabled\": true}]", "[]")
    );
}
