//! `ouro-v2 plugin install`, `plugin list` and `plugin remove`: what an agent has besides its own
//! skills.
//!
//! - One from a git repository is copied into the bundle's `plugins/` and pinned in
//!   `plugins.lock.json` to the commit and the files it had, so it goes with the agent to its
//!   other computers and never changes by itself.
//! - One of Desk's repository is only named, in `plugins` in `agent.json`, and moves with Desk.
//!
//! A running agent has either from its next turn.

use crate::ax::{AxRef, TOOL_NAME, one_line};
use crate::mcp_doctor::refuse_v1;
use crate::memory_cli::{agent_ref, count, finish};
use crate::{ExecResult, OutcomeBuilder, Parsed, absolute, arg, failure, flag};
use ouro_core::ouro_cli::agent_word;
use ouro_daemon::{Daemon, agent_json, hands::desk};
use ouro_hands::plugins::{
    Lockfile, PinEntry, Plugin, PluginError, PluginStore, git, is_kebab_name, load_plugin,
    tree_digest, verify_pin,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(crate) const INSTALL: &str = "plugin install";
pub(crate) const LIST: &str = "plugin list";
pub(crate) const REMOVE: &str = "plugin remove";
const LOCKFILE: &str = "plugins.lock.json";

struct Problem(&'static str, String, String);

type Done<T> = Result<T, Problem>;

pub(crate) fn run(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let root = daemon.bundle().root();
    let action = p.command.as_str();
    let done = match refuse_v1(action, root) {
        Some(refusal) => return finish(refusal, "", &daemon.redactor()),
        None if action == INSTALL => install(p, root),
        None if action == REMOVE => remove(root, arg(p, "plugin").unwrap_or_default()),
        None => list(root),
    };
    let (mut text, data, how) = match done {
        Ok(done) => done,
        Err(Problem(code, problem, fix)) => {
            return finish(failure(action, code, problem, fix), "", &daemon.redactor());
        }
    };
    let mut out = OutcomeBuilder::done(action, text.lines().next().unwrap_or_default());
    out.target = Some(match data["plugin"].as_str() {
        Some(name) => AxRef {
            kind: "plugin".into(),
            id: name.into(),
            name: None,
        },
        None => agent_ref(agent),
    });
    out.postcondition.how = how.into();
    if data["changed"] == true
        && let Some(sync) = crate::sync::report(root, daemon.clock().now_ms())
    {
        text.push_str(&format!("\nbundle sync: {}", crate::sync::says(&sync).1));
    }
    out.data = Some(data);
    finish(out, &text, &daemon.redactor())
}

/// Where a plugin comes from: what git fetches, and the folder in it.
struct Source {
    url: String,
    folder: Option<String>,
}

fn source(given: &str) -> Done<Source> {
    let unusable = |why: &str| {
        Problem(
            "plugin_source_invalid",
            format!("`{given}` {why}"),
            "give a git repository, such as `github:ourostack/desk:plugins/people-skills`, an https address or a folder on this computer".into(),
        )
    };
    if let Some(rest) = given.strip_prefix("github:") {
        let (repo, folder) = match rest.split_once(':') {
            Some((repo, folder)) => (repo, Some(folder.to_string())),
            None => (rest, None),
        };
        let word = |w: &str| {
            !w.is_empty()
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !repo
            .split_once('/')
            .is_some_and(|(a, b)| word(a) && word(b))
        {
            return Err(unusable("isn't `github:<owner>/<repository>[:<folder>]`"));
        }
        return Ok(Source {
            url: format!("https://github.com/{repo}.git"),
            folder,
        });
    }
    if let Some((scheme, rest)) = given.split_once("://") {
        // The source is saved in the bundle, which is pushed to the agent's other computers.
        let who = rest
            .split('/')
            .next()
            .and_then(|host| host.rsplit_once('@'));
        if who.is_some() && scheme != "ssh" {
            return Err(Problem(
                "plugin_source_invalid",
                "the address has a sign-in in it, which would be saved in the agent's files".into(),
                "leave it out, and sign git in to that host instead".into(),
            ));
        }
        return Ok(Source {
            url: given.into(),
            folder: None,
        });
    }
    let path = absolute(Path::new(given.strip_prefix("local:").unwrap_or(given)));
    if path.is_dir() {
        return Ok(Source {
            url: path.display().to_string(),
            folder: None,
        });
    }
    if given.starts_with("git@") {
        return Ok(Source {
            url: given.into(),
            folder: None,
        });
    }
    Err(unusable("is no git repository, and no folder here"))
}

/// Fetches `version` of the source into `to`; the plugin's folder there and the commit it is.
fn fetch(source: &Source, version: Option<&str>, to: &Path) -> Done<(PathBuf, String)> {
    let fetched = (|| {
        git(to, &["init", "-q"])?;
        let what = version.unwrap_or("HEAD");
        let fetch = [
            "fetch",
            "-q",
            "--depth",
            "1",
            "--no-recurse-submodules",
            "--",
        ];
        git(to, &[&fetch[..], &[source.url.as_str(), what]].concat())?;
        git(to, &["checkout", "-q", "--detach", "FETCH_HEAD"])?;
        git(to, &["rev-parse", "HEAD"])
    })();
    let commit = fetched.map_err(|why: PluginError| {
        Problem(
            "plugin_fetch_failed",
            one_line(&why.to_string()),
            match version {
                Some(version) => format!("check that the repository is right and has a branch, tag or whole commit called `{version}`"),
                None => "check the repository, and that git here may read it".into(),
            },
        )
    })?;
    let Some(folder) = &source.folder else {
        return Ok((to.to_path_buf(), commit));
    };
    let inside = to.canonicalize().ok().and_then(|top| {
        let found = top.join(folder).canonicalize().ok()?;
        (found.starts_with(&top) && found.is_dir()).then_some(found)
    });
    match inside {
        Some(found) => Ok((found, commit)),
        None => Err(Problem(
            "plugin_source_invalid",
            format!("the repository has no folder `{folder}`"),
            "correct what follows the repository's name".into(),
        )),
    }
}

fn read_lock(root: &Path) -> Done<Lockfile> {
    let file = root.join(LOCKFILE);
    if !file.exists() {
        return Ok(Lockfile::default());
    }
    Lockfile::load(&file).map_err(|e| {
        Problem(
            "plugin_lock_unreadable",
            format!("{} can't be read: {e}", file.display()),
            "mend that file, or restore it from the agent's git history, then run this again"
                .into(),
        )
    })
}

/// What the agent at `root` has and what is wrong with it, read afresh. `None` when it can't be
/// opened at all.
fn loaded(root: &Path) -> Option<(Vec<Plugin>, Vec<String>)> {
    let daemon = Daemon::open(root).ok()?;
    let extensions = daemon.extensions();
    Some((
        extensions.plugins.clone(),
        extensions.plugin_diagnostics.clone(),
    ))
}

type Said = (String, Value, &'static str);

fn install(p: &Parsed, root: &Path) -> Done<Said> {
    let given = arg(p, "source").unwrap_or_default();
    let version = flag(p, "version");
    if given == "desk" {
        return Ok((
            "Every agent has Desk without installing it. To turn it off, set `\"desk\": false` in agent.json".into(),
            json!({"plugin": "desk", "changed": false}),
            "Desk comes with ouro-v2",
        ));
    }
    if is_kebab_name(given) && !absolute(Path::new(given)).is_dir() {
        return install_named(root, given, version);
    }
    let source = source(given)?;
    let cannot = |why: String| {
        Problem(
            "plugin_install_failed",
            why,
            format!(
                "check that {} can be written, then run this again",
                root.display()
            ),
        )
    };
    let scratch = tempfile::tempdir().map_err(|e| cannot(e.to_string()))?;
    let (folder, commit) = fetch(&source, version, scratch.path())?;
    let bad = |why: PluginError| {
        // Where it was fetched to means nothing to who reads this.
        let here = scratch.path().canonicalize().unwrap_or_default();
        let why = why.to_string().replace(&format!("{}/", here.display()), "");
        Problem(
            "plugin_invalid",
            format!("what is there isn't a plugin {TOOL_NAME} can use: {why}"),
            "give the folder that has the plugin's `plugin.json` or `.claude-plugin/plugin.json`, or have its author mend it".into(),
        )
    };
    let plugin = load_plugin(&folder).map_err(bad)?;
    let name = plugin.name.clone();
    let entry = PinEntry {
        source: given.to_string(),
        commit: commit.clone(),
        sha256: tree_digest(&folder).map_err(bad)?,
    };
    let mut lock = read_lock(root)?;
    let store = PluginStore::new(root.join("plugins"));
    let place = store.path_for(&name);
    let short = commit.get(..12).unwrap_or(&commit).to_string();
    let data = |changed: bool| {
        json!({
            "plugin": name, "version": plugin.version, "commit": commit, "changed": changed,
            "skills": plugin.skills.iter().map(|s| &s.name).collect::<Vec<_>>(),
            "hooks": plugin.hooks.is_some(),
            "mcp_servers": plugin.mcp_servers.iter().map(|s| &s.name).collect::<Vec<_>>(),
        })
    };
    if let Some(has) = lock.get(&name) {
        let same = has.sha256 == entry.sha256 && verify_pin(&place, has).is_ok();
        if same {
            return Ok((
                format!("Plugin '{name}' is already installed, the same as this one"),
                data(false),
                "compared its files with the ones just fetched",
            ));
        }
        return Err(Problem(
            "plugin_already_installed",
            format!(
                "the agent has plugin `{name}` already, from {} at {}, and this one is at {short}",
                has.source,
                has.commit.get(..12).unwrap_or(&has.commit)
            ),
            format!("to change it, run `{TOOL_NAME} plugin remove {name}`, then this again"),
        ));
    }
    if place.exists() {
        return Err(Problem(
            "plugin_already_installed",
            format!("{} is there already, and isn't installed", place.display()),
            "move that folder away, then run this again".into(),
        ));
    }
    let before = loaded(root).map(|(_, wrong)| wrong).unwrap_or_default();
    let file = root.join(LOCKFILE);
    let was = std::fs::read(&file).ok();
    let undo = || {
        match &was {
            Some(bytes) => drop(std::fs::write(&file, bytes)),
            None => drop(std::fs::remove_file(&file)),
        }
        let _ = std::fs::remove_dir_all(&place);
    };
    // Its files go in before its pin: a running agent loads it as soon as it is pinned.
    store
        .install(&name, &folder, &entry, false)
        .and_then(|_| lock.pin(&name, entry))
        .and_then(|()| lock.save(&file))
        .map_err(|e| {
            undo();
            cannot(e.to_string())
        })?;
    let (has, wrong) = loaded(root).unwrap_or_default();
    let new: Vec<&String> = wrong.iter().filter(|why| !before.contains(why)).collect();
    if !new.is_empty() || !has.iter().any(|p| p.name == name) {
        undo();
        let why = new.iter().map(|why| one_line(why)).collect::<Vec<_>>();
        return Err(Problem(
            "plugin_invalid",
            format!(
                "the agent can't use plugin `{name}`, so it was taken out again: {}",
                why.join("; ")
            ),
            "remove the plugin it clashes with first, or have its author mend it".into(),
        ));
    }
    let mut text = format!(
        "Plugin '{name}' installed at {} ({} at {short}). {} has {} from its next turn.",
        place.display(),
        plugin.version,
        agent_word(root),
        count(plugin.skills.len(), "its skill", "its skills"),
    );
    if plugin.hooks.is_some() {
        text.push_str(&format!("\nIt has hooks: programs of its own that run on this computer during the agent's turns. They are in {}.", place.display()));
    }
    if !plugin.mcp_servers.is_empty() {
        let names = plugin.mcp_servers.iter().map(|s| format!("`{}`", s.name));
        text.push_str(&format!("\n{TOOL_NAME} doesn't start a plugin's MCP servers by itself. To use {}, add it to `mcpServers` in agent.json.", names.collect::<Vec<_>>().join(", ")));
    }
    Ok((
        text,
        data(true),
        "opened the agent again and found the plugin among what it loads",
    ))
}

/// Installs a plugin of Desk's repository.
fn install_named(root: &Path, name: &str, version: Option<&str>) -> Done<Said> {
    if version.is_some() {
        return Err(Problem(
            "plugin_source_invalid",
            format!("`{name}` is one of Desk's plugins, which come at Desk's own version"),
            format!(
                "leave out --version, or pin it yourself with `{TOOL_NAME} plugin install github:ourostack/desk:plugins/{name} --version <tag>`"
            ),
        ));
    }
    if read_lock(root)?.get(name).is_some() {
        return Err(Problem(
            "plugin_already_installed",
            format!("the agent has a plugin `{name}` already, pinned in {LOCKFILE}"),
            format!("to change it, run `{TOOL_NAME} plugin remove {name}`, then this again"),
        ));
    }
    let Some(home) = crate::user_home_dir() else {
        return Err(Problem(
            "no_home",
            "your home folder can't be found, and Desk's plugins are kept there".into(),
            "set HOME and run this again".into(),
        ));
    };
    let mut got = Ok(());
    desk::fetch(&home, false, &[name.to_string()], |result| got = result);
    let plugin = got.and_then(|()| desk::load_named(&home, name)).map_err(|why| {
        Problem(
            "plugin_fetch_failed",
            why,
            "give one of the plugins at https://github.com/ourostack/desk/tree/main/plugins, or a repository such as `github:<owner>/<repository>:<folder>`".into(),
        )
    })?;
    let changed = agent_json::name_plugin(root, name, true).map_err(unwritable)?;
    let text = if changed {
        format!(
            "Plugin '{name}' installed from Desk's repository, and kept up to date with it. {} has {} from its next turn.",
            agent_word(root),
            count(plugin.skills.len(), "its skill", "its skills")
        )
    } else {
        format!("Plugin '{name}' is already installed")
    };
    let skills: Vec<&String> = plugin.skills.iter().map(|s| &s.name).collect();
    Ok((
        text,
        json!({"plugin": name, "version": plugin.version, "changed": changed, "skills": skills}),
        "fetched it, and named it in agent.json",
    ))
}

fn unwritable(why: String) -> Problem {
    Problem(
        "agent_json_unwritable",
        why,
        "mend agent.json, then run this again".into(),
    )
}

/// The plugins `agent.json` names, and the ones v1 wrote there, which ouro-v2 doesn't load.
fn named(root: &Path) -> (Vec<String>, Vec<String>) {
    let text = std::fs::read_to_string(root.join("agent.json")).unwrap_or_default();
    let agent: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let all = agent["plugins"].as_array().cloned().unwrap_or_default();
    let words = |of: fn(&Value) -> Option<&str>| {
        all.iter()
            .filter_map(of)
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    (words(|p| p.as_str()), words(|p| p["id"].as_str()))
}

fn list(root: &Path) -> Done<Said> {
    let agent = agent_word(root);
    let lock = read_lock(root)?;
    let store = PluginStore::new(root.join("plugins"));
    let mut lines = Vec::new();
    let mut plugins = Vec::new();
    let mut add = |name: &str, from: String, problem: Option<String>| {
        lines.push(format!("  - {name}\n      {from}"));
        lines.extend(
            problem
                .iter()
                .map(|why| format!("      not in use: {}", one_line(why))),
        );
        plugins.push(json!({"plugin": name, "from": from, "problem": problem}));
    };
    for (name, pin) in &lock.plugins {
        let place = store.path_for(name);
        let problem = verify_pin(&place, pin).and_then(|()| load_plugin(&place).map(drop));
        let commit = pin.commit.get(..12).unwrap_or(&pin.commit);
        let from = format!("from {} at {commit}", pin.source);
        add(name, from, problem.err().map(|e| e.to_string()));
    }
    let (desks, v1s) = named(root);
    let home = crate::user_home_dir();
    for name in desks {
        let problem = home
            .as_deref()
            .and_then(|home| desk::load_named(home, &name).err());
        add(&name, "from Desk's repository".into(), problem);
    }
    for name in v1s {
        let why = format!(
            "v1 installed it, and {TOOL_NAME} doesn't read that. Remove it, then install it again"
        );
        add(&name, "from v1".into(), Some(why));
    }
    let text = if plugins.is_empty() {
        format!("No plugins enabled for agent '{agent}'.")
    } else {
        format!(
            "Plugins enabled for agent '{agent}' ({}):\n{}",
            plugins.len(),
            lines.join("\n")
        )
    };
    Ok((
        text,
        json!({"plugins": plugins}),
        "read agent.json and plugins.lock.json, and checked each plugin's files against its pin",
    ))
}

fn remove(root: &Path, name: &str) -> Done<Said> {
    let mut lock = read_lock(root)?;
    let mut text = format!(
        "Plugin '{name}' removed. {} is without it from its next turn.",
        agent_word(root)
    );
    let pinned = lock.plugins.remove(name);
    if let Some(pin) = &pinned {
        let place = PluginStore::new(root.join("plugins")).path_for(name);
        let as_installed = verify_pin(&place, pin).is_ok();
        // The pin goes first, so a running agent never looks for files that are gone.
        lock.save(&root.join(LOCKFILE)).map_err(|e| {
            Problem(
                "plugin_remove_failed",
                e.to_string(),
                format!(
                    "check that {} can be written, then run this again",
                    root.display()
                ),
            )
        })?;
        if as_installed {
            if let Err(e) = std::fs::remove_dir_all(&place) {
                text.push_str(&format!(
                    "\nIts files are still in {}: {e}",
                    place.display()
                ));
            }
        } else if place.exists() {
            text.push_str(&format!(
                "\nIts files were changed since it was installed, so they were left in {}.",
                place.display()
            ));
        }
    }
    let unnamed = agent_json::name_plugin(root, name, false).map_err(unwritable)?;
    if pinned.is_none() && !unnamed {
        let (mut has, v1s) = named(root);
        has.extend(lock.plugins.keys().cloned());
        has.extend(v1s);
        let mut refusal = format!("the agent has no plugin `{name}`");
        if name == "desk" {
            refusal = "Desk comes with every agent, and isn't an installed plugin".into();
        }
        let fix = match (name, has.is_empty()) {
            ("desk", _) => "to turn it off, set `\"desk\": false` in agent.json".into(),
            (_, true) => "nothing needs removing: it has none".into(),
            _ => format!("give one it has: {}", has.join(", ")),
        };
        return Err(Problem("plugin_not_installed", refusal, fix));
    }
    Ok((
        text,
        json!({"plugin": name, "changed": true}),
        "took it out of plugins.lock.json and agent.json",
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_what_git_fetches_and_the_folder_in_it() {
        let read = |given: &str| source(given).map(|s| (s.url, s.folder)).ok();
        let https = "https://github.com/a/b.git".to_string();
        assert_eq!(
            read("github:a/b:plugins/x"),
            Some((https.clone(), Some("plugins/x".into())))
        );
        assert_eq!(read("github:a/b"), Some((https.clone(), None)));
        assert_eq!(read(&https), Some((https.clone(), None)));
        assert!(read("ssh://git@example.com/a/b.git").is_some());
        assert!(read("git@example.com:a/b.git").is_some());
        for bad in [
            "github:a",
            "github:a/b/c",
            "github:-a/b c",
            "https://me:token@github.com/a/b.git",
            "/no/such/folder",
        ] {
            assert!(read(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_folder_of_a_repository_is_taken_and_one_outside_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("plugins/x")).unwrap();
        std::fs::write(repo.join("plugins/x/a"), "1").unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo, &["add", "-A"]).unwrap();
        let me = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(&repo, &[&me[..], &["commit", "-qm", "one"]].concat()).unwrap();
        let head = git(&repo, &["rev-parse", "HEAD"]).unwrap();
        let get = |folder: &str, version: Option<&str>| {
            let to = tempfile::tempdir().unwrap();
            let source = Source {
                url: repo.display().to_string(),
                folder: Some(folder.into()),
            };
            fetch(&source, version, to.path())
                .map(|(at, commit)| (at.join("a").is_file(), commit))
                .map_err(|why| why.0)
        };
        assert_eq!(get("plugins/x", None), Ok((true, head.clone())));
        assert_eq!(get("plugins/x", Some(&head)), Ok((true, head)));
        assert_eq!(get("../..", None), Err("plugin_source_invalid"));
        assert_eq!(get("plugins/y", None), Err("plugin_source_invalid"));
        assert_eq!(get("plugins/x", Some("v9")), Err("plugin_fetch_failed"));
    }
}
