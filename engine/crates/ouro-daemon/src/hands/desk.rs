//! Desk is built into every agent: its skills and its MCP server come from the release that
//! `desk.lock.json` pins, the same Desk that Claude Code, Codex and Copilot run.
//!
//! An agent works at its own desk, `<bundle>/desk`, through the `desk` server, and at each other
//! desk `desks` names in agent.json through `desk-<name>`. `"desk": false` turns it off.
//!
//! [`fetch`] puts the release at `~/.cache/ouroboros/desk/<tree>`, which v1 shares, when a daemon
//! starts. Everything else only reads that copy, so no other command touches the network.

use crate::STATIC_INSTRUCTIONS;
use crate::hands::mcp_client::{McpEntryTransport, McpServerEntry};
use ouro_hands::plugins::{Plugin, fetch_pinned_git, git};
use ouro_hands::skills::{Source, load_skills_dir};
use ouro_mind::bundle::desk_roots;
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SERVER: &str = "desk";
/// The record, friend notes and friction have tools of their own that write to the same folder,
/// so this says what Desk's are for and rules nothing out.
const CARDS: &str =
    "Track work that outlives a turn as cards on your desk through its `mcp__desk` tools.";
/// Names the tree a copy holds; v1 writes the same file.
const STAMP: &str = ".ouro-desk.json";

#[derive(Debug, Clone, Deserialize)]
struct Lock {
    repository: String,
    path: String,
    version: String,
    commit: String,
    tree: String,
}

fn lock() -> Lock {
    #[allow(clippy::expect_used)] // Compiled in; the tests read it.
    serde_json::from_str(include_str!("../../desk.lock.json")).expect("desk.lock.json is valid")
}

fn holds(dir: &Path, tree: &str) -> bool {
    std::fs::read_to_string(dir.join(STAMP))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|stamp| stamp["tree"] == tree)
}

fn cache(home: &Path) -> PathBuf {
    home.join(".cache/ouroboros/desk")
}

/// Fetches the pinned release unless this machine has it.
pub fn fetch(home: &Path) -> Result<(), String> {
    let lock = lock();
    let url = format!("https://github.com/{}.git", lock.repository);
    fetch_from(&url, &lock, &cache(home))
}

fn fetch_from(url: &str, lock: &Lock, cache: &Path) -> Result<(), String> {
    let target = cache.join(&lock.tree);
    if holds(&target, &lock.tree) {
        return Ok(());
    }
    std::fs::create_dir_all(cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let scratch = cache.join(format!(".fetch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let fetched = fetch_into(url, lock, &scratch, &target);
    let _ = std::fs::remove_dir_all(&scratch);
    fetched
}

fn fetch_into(url: &str, lock: &Lock, scratch: &Path, target: &Path) -> Result<(), String> {
    fetch_pinned_git(url, &lock.commit, scratch).map_err(|e| e.to_string())?;
    let desk = scratch.join(&lock.path);
    let tree =
        git(scratch, &["rev-parse", &format!("HEAD:{}", lock.path)]).map_err(|e| e.to_string())?;
    if tree.trim() != lock.tree {
        return Err(format!(
            "{} is tree {tree}, but the lock pins {}",
            lock.path, lock.tree
        ));
    }
    let stamp = json!({"repository": lock.repository, "version": lock.version,
        "commit": lock.commit, "tree": lock.tree});
    let moved = std::fs::write(desk.join(STAMP), stamp.to_string()).and_then(|()| {
        // A copy without its stamp is a broken one.
        let _ = std::fs::remove_dir_all(target);
        std::fs::rename(&desk, target)
    });
    match moved {
        // Another daemon may have put its own copy there first.
        Err(e) if !holds(target, &lock.tree) => Err(format!("{}: {e}", target.display())),
        _ => Ok(()),
    }
}

/// The pinned Desk as a plugin, or why this machine has none.
pub fn load(home: &Path) -> Result<Plugin, String> {
    let lock = lock();
    let root = cache(home).join(&lock.tree);
    if !holds(&root, &lock.tree) {
        return Err(format!("Desk {} is not on this machine yet", lock.version));
    }
    let skills = load_skills_dir(&root.join("skills"), &Source::Plugin(SERVER.into()))
        .map_err(|e| e.to_string())?;
    Ok(Plugin {
        name: SERVER.into(),
        version: lock.version,
        description: "Durable work: tracks, tasks, friction and lessons".into(),
        root,
        skills,
        mcp_servers: Vec::new(),
        hooks: None,
        contract: None,
    })
}

/// A server for the agent's own desk and one for each other desk that is on this machine.
pub(crate) fn servers(desk: &Plugin, bundle: &Path) -> Vec<McpServerEntry> {
    let boot = desk.root.join("mcp/bootstrap.cjs");
    desk_roots(bundle)
        .into_iter()
        .filter(|(_, folder)| folder.is_dir())
        .map(|(name, folder)| McpServerEntry {
            name: name.map_or_else(|| SERVER.into(), |name| format!("{SERVER}-{name}")),
            transport: McpEntryTransport::Stdio {
                command: "node".into(),
                args: [boot.as_path(), Path::new("--root"), &folder]
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .into(),
                env: Default::default(),
                cwd: Some(desk.root.clone()),
            },
            require_approval: false,
            sampling: false,
        })
        .collect()
}

/// An agent's instructions: with how to use Desk only when Desk serves its own desk, since an
/// agent told to use tools it doesn't have goes looking for them.
pub(crate) fn instructions(servers: &[McpServerEntry]) -> Arc<str> {
    if servers.iter().any(|s| s.name == SERVER) {
        format!("{STATIC_INSTRUCTIONS} {CARDS}").into()
    } else {
        STATIC_INSTRUCTIONS.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Daemon;
    use std::fs;

    fn skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir.join(name)).unwrap();
        let text = format!("---\nname: {name}\ndescription: {body}\n---\n{body}\n");
        fs::write(dir.join(name).join("SKILL.md"), text).unwrap();
    }

    /// A home holding a copy of Desk under the tree this build pins.
    fn home_with_desk() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let root = cache(home.path()).join(lock().tree);
        skill(&root.join("skills"), "start-task", "from Desk");
        skill(&root.join("skills"), "mine", "from Desk");
        fs::write(root.join(STAMP), json!({"tree": lock().tree}).to_string()).unwrap();
        home
    }

    fn agent(config: serde_json::Value) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent.json"), config.to_string()).unwrap();
        fs::create_dir_all(dir.path().join("desk")).unwrap();
        skill(&dir.path().join("skills"), "mine", "my own");
        dir
    }

    /// Whether a conversation turn is told to use Desk's tools, checked in the prompt it sends.
    fn told_of_desk(daemon: &Daemon) -> bool {
        let turn = crate::TurnRequest::new("s", "hi");
        let system = daemon.conversation_turn_config(&turn, "m").system;
        let told = system.iter().any(|block| block.text.contains("mcp__desk"));
        assert_eq!(told, daemon.instructions.contains("mcp__desk"));
        told
    }

    fn server_names(daemon: &Daemon) -> Vec<String> {
        let (entries, _) = daemon.mcp_entries();
        entries.into_iter().map(|e| e.name).collect()
    }

    #[test]
    fn every_agent_has_desk_for_each_of_its_desks_unless_it_opts_out() {
        let home = home_with_desk();
        let ari = tempfile::tempdir().unwrap();
        let desks = json!({"ari": ari.path(), "elsewhere": "/no/such/desk"});
        let bundle = agent(json!({"name": "a", "desks": desks}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        assert!(
            server_names(&daemon).is_empty(),
            "opening alone adds nothing"
        );
        assert!(!told_of_desk(&daemon));
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert_eq!(server_names(&daemon), ["desk", "desk-ari"]);
        assert!(told_of_desk(&daemon));
        let skills = &daemon.extensions().skills;
        assert_eq!(skills.get("start-task").unwrap().description, "from Desk");
        assert_eq!(skills.get("mine").unwrap().description, "my own");

        let (entries, _) = daemon.mcp_entries();
        let McpEntryTransport::Stdio { command, args, .. } = &entries[1].transport else {
            panic!("Desk runs as a command");
        };
        assert_eq!(command, "node");
        assert!(args[0].ends_with("bootstrap.cjs"), "{args:?}");
        assert_eq!(
            args[1..],
            ["--root".to_string(), ari.path().display().to_string()]
        );

        let bundle = agent(json!({"name": "a", "desk": false}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert!(server_names(&daemon).is_empty());
        assert!(daemon.desk().is_none());
        assert!(!told_of_desk(&daemon));
        assert!(daemon.extensions().skills.get("start-task").is_none());
    }

    #[test]
    fn a_server_the_agent_configured_as_desk_is_the_one_it_gets() {
        let home = home_with_desk();
        let bundle = agent(json!({"name": "a", "mcpServers": {"desk": {"command": "my-desk"}}}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert!(!told_of_desk(&daemon), "those are not Desk's tools");
        let (entries, _) = daemon.mcp_entries();
        assert_eq!(entries.len(), 1);
        assert!(matches!(&entries[0].transport,
            McpEntryTransport::Stdio { command, .. } if command == "my-desk"));
    }

    #[test]
    fn a_skill_added_while_the_daemon_runs_leaves_desk_in_place() {
        let home = home_with_desk();
        let bundle = agent(json!({"name": "a"}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        skill(&bundle.path().join("skills"), "new", "just written");
        daemon.refresh_bundle();
        let skills = &daemon.versions.latest().extensions.skills;
        assert!(skills.get("new").is_some());
        assert!(skills.get("start-task").is_some());
    }

    #[test]
    fn a_fetch_leaves_only_the_pinned_tree_and_never_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("desk-repo");
        skill(&repo.join("plugins/desk/skills"), "start-task", "from Desk");
        let run = |args: &[&str]| git(&repo, args).unwrap().trim().to_string();
        run(&["init", "-q"]);
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "desk",
        ]);
        let mut pin = Lock {
            repository: "ourostack/desk".into(),
            path: "plugins/desk".into(),
            version: "1.0.0".into(),
            commit: run(&["rev-parse", "HEAD"]),
            tree: "0".repeat(40),
        };
        let url = repo.to_string_lossy().into_owned();
        let cache = dir.path().join("cache");
        let left = || fs::read_dir(&cache).unwrap().count();

        let why = fetch_from(&url, &pin, &cache).unwrap_err();
        assert!(why.contains("but the lock pins 0000"), "{why}");
        assert_eq!(left(), 0, "a tree the lock doesn't pin is thrown away");

        pin.tree = run(&["rev-parse", "HEAD:plugins/desk"]);
        // A copy cut off before its stamp was written is replaced.
        fs::create_dir_all(cache.join(&pin.tree)).unwrap();
        fetch_from(&url, &pin, &cache).unwrap();
        assert!(
            cache
                .join(&pin.tree)
                .join("skills/start-task/SKILL.md")
                .is_file()
        );
        assert_eq!(left(), 1);
        fetch_from("/no/such/repo", &pin, &cache).unwrap();
    }

    #[test]
    fn a_machine_without_the_pinned_desk_says_so() {
        let home = tempfile::tempdir().unwrap();
        let why = load(home.path()).unwrap_err();
        assert!(
            why.contains(&lock().version) && why.contains("not on this machine"),
            "{why}"
        );
        let bundle = agent(json!({"name": "a"}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert_eq!(daemon.desk().unwrap().unwrap_err(), why);
        assert!(!told_of_desk(&daemon));
        assert!(server_names(&daemon).is_empty());
    }
}
