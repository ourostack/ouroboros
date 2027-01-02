//! Desk is built into every agent: its skills and its MCP server come from the release that
//! `desk.lock.json` pins, the same Desk that Claude Code, Codex and Copilot run.
//!
//! An agent works at its own desk, `<bundle>/desk`, through the `desk` server, and at each other
//! desk `desks` names in agent.json through `desk-<name>`. `desk-web` opens a private copy of the
//! person's own signed-in browser. `"desk": false` turns them all off.
//!
//! `"plugins"` in agent.json names other plugins of that repository, such as `people-skills`, whose
//! skills the agent also wants. They come from the same pinned commit, so what moves Desk moves
//! them.
//!
//! Both are at `~/.cache/ouroboros/desk-v2/<commit>/<name>`, Desk's own under `desk`. v1 keeps its
//! copies beside that folder, in `desk`, and deletes there what no v1 version runs. [`fetch`] gets
//! the release when a daemon starts, and [`restore`] gets it again when one of Desk's servers
//! starts and the copy is gone. A plugin named later, or one that didn't come, downloads while the
//! agent works ([`fetch_plugins`]); a file beside it says why it isn't here yet ([`missing`]).

use crate::hands::mcp_client::{McpEntryTransport, McpServerEntry};
use crate::{PSYCHE, STATIC_INSTRUCTIONS};
use ouro_arc::ArcStore;
use ouro_core::{
    CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_hands::plugins::{Plugin, fetch_pinned_git, git, is_kebab_name};
use ouro_hands::skills::{Source, load_skills_dir};
use ouro_mind::bundle::desk_roots;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

pub(crate) const SERVER: &str = "desk";
/// The browser's server. It serves no desk.
pub const BROWSER: &str = "desk-web";
/// What runs [`BROWSER`], from Desk's folder.
const BROWSER_PROGRAM: &str = "mcp/web.cjs";
/// The record, friend notes and friction have tools of their own that write to the same folder,
/// so this says what Desk's are for and rules nothing out. An ask gets its card before the task or
/// job that does it: told only to use a card, live models scheduled the work and made none.
const CARDS: &str = "Track work that outlives a turn as cards on your desk through its `mcp__desk` tools. \
    When someone asks for something that outlasts this turn, put it on a card yourself, in their own words, before you answer; a yes to something you suggested counts like an ask. \
    A card is `processing` once they've asked for it or said yes, so the work starts; while it's still being talked about it's `drafting`, and nothing starts. \
    schedule_task and hand_off get the work done but don't keep the ask, so make the card first and name it in their prompt. \
    Give it a step for each thing they asked: something you can finish and tell them about by itself, so two things that could finish on different days are two steps. \
    Once they say yes to something they'll go on using, give it to them as something they can open on their phone. \
    If it can go wrong later, also write a `## Keep checking` section on its card, with three lines: `Every:` how often, such as `1d`; `Look at:` the live thing they use; `Compare with:` the place outside it that knows the truth. \
    Once the work is done, a turn makes that check each time until the section or the card goes; tell them you'll look after it until they say stop. \
    If a simpler thing than software does it, such as a plan on paper, build none and leave that section out: step 1 on its card, before the one that makes it, settles who will see it go wrong and who picks it up then. \
    When it's asked again, go back to that card. `task_create`'s answer shows the closest cards: you judge whether one is the same ask, and if so its `task_update` folds yours into it. \
    A question about how something is going is answered by looking; it makes no card and changes none. \
    When you look into why something failed, put what you found on its card, at the part it's about, before you start work on it; a diary note isn't enough. A job you start for it names that card. \
    Use the desk in the asker's name if you have access to it, otherwise the desk of whoever they're asking through.";
/// Names the tree a copy holds.
const STAMP: &str = ".ouro-desk.json";
/// Written beside a release's plugins when a daemon starts with it, so its age says how long ago
/// that was.
const USED: &str = ".used";
/// How long after a daemon last started with a release its copy is kept. harness-small-fixes chose
/// a week on 2026-12-25 (ouroboros#3618): agents on one machine move to a new build within hours,
/// and an older daemon whose copy went gets it again. A guess, not measured.
const KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long after a plugin's download began, or failed, a running agent tries it again.
/// plugins-load-on-install chose a minute on 2026-12-25, as long as Node waits
/// (`ouro-cli::prepare_desk`). A guess, not measured.
const TRY_AGAIN: Duration = Duration::from_secs(60);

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

/// A card, by its folder, with the one whose words it takes over.
type Written = (String, Option<String>);

/// Which tool of one of the desks `call` is for.
fn desk_tool(call: &ToolCall) -> Option<&str> {
    let (server, tool) = call.name.strip_prefix("mcp__")?.split_once("__")?;
    // Another desk's server is `desk-<name>`.
    (server != BROWSER && (server == SERVER || server.starts_with("desk-"))).then_some(tool)
}

/// The cards that `call` writes, when it is for a tool of one of the desks.
pub(crate) fn cards_written(call: &ToolCall) -> Vec<Written> {
    let text = |field: &str| call.input[field].as_str().map(str::to_owned);
    match desk_tool(call).unwrap_or_default() {
        "task_create" | "task_update" | "task_archive" | "task_signoff" => {
            let from = text("slug");
            let to = ["into_task", "to_slug"].into_iter().filter_map(text);
            let to = to.map(|to| (to, from.clone()));
            to.chain(from.clone().map(|card| (card, None))).collect()
        }
        "desk_save" => {
            let files = call.input["files"].as_array().into_iter().flatten();
            let files = files.filter_map(|file| file["path"].as_str());
            let paths = call.input["paths"].as_array().into_iter().flatten();
            (paths.filter_map(Value::as_str).chain(files))
                .filter_map(|path| Some((card_at(path)?, None)))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The card that `answer` to `call` says it wrote: Desk gives a new card another name when the one
/// it was given is taken, and a handle names a card without saying its folder.
pub(crate) fn card_answered(call: &ToolCall, answer: &str) -> Option<Written> {
    let field = match desk_tool(call)? {
        "task_create" => "\"path\":",
        "task_update" if call.input["handle"].is_string() => "\"to\":",
        _ => return None,
    };
    let (_, rest) = answer.split_once(field)?;
    let path = rest.trim_start().strip_prefix('"')?.split('"').next()?;
    let card = card_at(path).or_else(|| path.rsplit('/').next().map(str::to_owned))?;
    Some((card, None))
}

/// The cards whose page or log `call` writes as a file.
fn card_files_written(call: &ToolCall) -> Vec<Written> {
    let text = |field: &str| call.input[field].as_str();
    let files = match call.name.as_str() {
        "write_file" | "append_file" | "edit_file" => {
            let path = text("path").map(str::to_owned);
            path.map(|path| (path, None)).into_iter().collect()
        }
        "apply_patch" => ouro_hands::patch::files_written(text("patch").unwrap_or_default()),
        _ => Vec::new(),
    };
    let card = |(path, from): (String, Option<String>)| {
        Some((card_at(&path)?, from.as_deref().and_then(card_at)))
    };
    files.into_iter().filter_map(card).collect()
}

/// `tools`, keeping which chat each card they write as a file is from.
pub(crate) struct KeepsCards {
    pub tools: Arc<dyn ToolExecutor>,
    pub arc: Arc<ArcStore>,
}

impl ToolExecutor for KeepsCards {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.descriptors()
    }

    fn describe_offered(&self, tools: &mut [ToolDescriptor], trust: Trust) {
        self.tools.describe_offered(tools, trust);
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.arc.keep_card_places(&card_files_written(call), ctx);
        self.tools.execute(call, ctx)
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        self.arc.keep_card_places(&card_files_written(call), ctx);
        self.tools.execute_cancellable(call, ctx, cancel)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

/// The card whose page or log `path` is.
fn card_at(path: &str) -> Option<String> {
    let (folder, file) = path.rsplit_once(['/', '\\'])?;
    let card = folder.rsplit(['/', '\\']).next()?;
    (matches!(file, "task.md" | "log.md") && !card.is_empty()).then(|| card.to_owned())
}

fn holds(dir: &Path, tree: &str) -> bool {
    std::fs::read_to_string(dir.join(STAMP))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|stamp| stamp["tree"] == tree)
}

fn cache(home: &Path) -> PathBuf {
    home.join(".cache/ouroboros/desk-v2")
}

/// Where the pinned Desk is, or will be.
pub(crate) fn root(home: &Path) -> PathBuf {
    cache(home).join(lock().commit).join(SERVER)
}

pub(super) fn pinned_root(home: &Path) -> Option<PathBuf> {
    let root = root(home);
    holds(&root, &lock().tree).then_some(root)
}

/// Fetches what a starting daemon uses unless this machine has it: the pinned Desk when `desk`,
/// and the plugins the agent names. Report that result before touching the retention markers:
/// a slow cache sweep must not hold up a daemon that has all its skills.
pub fn fetch(home: &Path, desk: bool, plugins: &[String], ready: impl FnOnce(Result<(), String>)) {
    let lock = lock();
    let cache = cache(home);
    let url = url(&lock);
    let desk = if desk {
        fetch_from(&url, &lock, &cache)
    } else {
        Ok(())
    };
    ready(desk.and_then(|()| fetch_plugins_from(&url, &lock, &cache, plugins)));
    clear_old(&cache, &lock.commit, SystemTime::now());
}

/// Fetches Desk again if its copy is gone.
pub(crate) fn restore(home: &Path) -> Result<(), String> {
    let lock = lock();
    fetch_from(&url(&lock), &lock, &cache(home))
        .map_err(|e| format!("cannot fetch Desk {}: {e}", lock.version))
}

/// Fetches the plugins an agent names, unless this machine has them.
pub(crate) fn fetch_plugins(home: &Path, plugins: &[String]) -> Result<(), String> {
    let lock = lock();
    fetch_plugins_from(&url(&lock), &lock, &cache(home), plugins)
}

fn url(lock: &Lock) -> String {
    format!("https://github.com/{}.git", lock.repository)
}

/// Marks `current` as used now, and deletes the other releases, and the downloads cut off midway,
/// that weren't used for [`KEPT`].
fn clear_old(cache: &Path, current: &str, now: SystemTime) {
    if cache.join(current).is_dir() {
        let _ = std::fs::write(cache.join(current).join(USED), "");
    }
    for entry in std::fs::read_dir(cache).into_iter().flatten().flatten() {
        let folder = entry.path();
        let used = std::fs::metadata(folder.join(USED))
            .or_else(|_| entry.metadata())
            .and_then(|m| m.modified());
        let old = used.is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > KEPT));
        if old && entry.file_name() != current {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// A folder of its own for one download: two of Desk's servers can start at once.
fn scratch(cache: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let folder = cache.join(format!(".fetch-{}-{next}", std::process::id()));
    // An earlier process with this number may have been cut off in the middle of one.
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

fn fetch_from(url: &str, lock: &Lock, cache: &Path) -> Result<(), String> {
    let target = cache.join(&lock.commit).join(SERVER);
    if holds(&target, &lock.tree) {
        return Ok(());
    }
    let scratch = scratch(cache);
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
    let moved = std::fs::write(desk.join(STAMP), stamp.to_string())
        .and_then(|()| target.parent().map_or(Ok(()), std::fs::create_dir_all))
        .and_then(|()| {
            std::fs::rename(&desk, target).or_else(|e| {
                // Another start may have put its own copy there first, and a server may run from it.
                if holds(target, &lock.tree) {
                    return Ok(());
                }
                // A copy without its stamp is a broken one.
                std::fs::remove_dir_all(target).map_err(|_| e)?;
                std::fs::rename(&desk, target)
            })
        });
    match moved {
        Err(e) if !holds(target, &lock.tree) => Err(format!("{}: {e}", target.display())),
        _ => Ok(()),
    }
}

/// Fetches the plugins an agent names from the pinned commit, unless this machine has them, and
/// keeps why one didn't come where [`missing`] finds it.
fn fetch_plugins_from(
    url: &str,
    lock: &Lock,
    cache: &Path,
    names: &[String],
) -> Result<(), String> {
    let kept = cache.join(&lock.commit);
    let missing = |name: &&String| is_kebab_name(name) && !kept.join(name).is_dir();
    let names: Vec<&String> = names.iter().filter(missing).collect();
    if names.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(&kept).map_err(|e| format!("{}: {e}", kept.display()))?;
    // Written first, so a disk that takes no files ends this before the download. Why the last try
    // failed stays until this one ends.
    for name in &names {
        let note = note(&kept, name);
        let why = std::fs::read_to_string(&note);
        std::fs::write(&note, why.unwrap_or_else(|_| "it is downloading".into()))
            .map_err(|e| format!("{}: {e}", note.display()))?;
    }
    let scratch = scratch(cache);
    let fetched = fetch_pinned_git(url, &lock.commit, &scratch).map_err(|e| e.to_string());
    let mut result = Ok(());
    // One the repository lacks doesn't keep the agent from the rest.
    for name in names {
        let (from, to) = (scratch.join("plugins").join(name), kept.join(name));
        let got = fetched.clone().and_then(|()| match from.is_dir() {
            true => std::fs::rename(&from, &to).map_err(|e| format!("{}: {e}", to.display())),
            false => Err(not_in_repository(lock, name)),
        });
        // Another daemon may have put its own copy there first, or the agent named it twice.
        let got = if to.is_dir() { Ok(()) } else { got };
        let _ = match &got {
            Ok(()) => std::fs::remove_file(note(&kept, name)),
            Err(why) => std::fs::write(note(&kept, name), why),
        };
        result = result.and(got);
    }
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// Why the plugin `name` isn't in `kept` yet. Its age says when it was last tried.
fn note(kept: &Path, name: &str) -> PathBuf {
    kept.join(format!(".{name}.missing"))
}

fn not_in_repository(lock: &Lock, name: &str) -> String {
    format!(
        "{} has no plugin `{name}` at Desk {}: correct the name in `plugins` in agent.json, or take it out",
        lock.repository, lock.version
    )
}

/// Why this machine doesn't have the plugin `name`, or `None` when it does.
pub(crate) fn missing(home: &Path, name: &str) -> Option<String> {
    let lock = lock();
    let kept = cache(home).join(&lock.commit);
    if !is_kebab_name(name) {
        return Some(format!(
            "`{name}` can't be a plugin's name: correct it in `plugins` in agent.json, or take it out"
        ));
    }
    if kept.join(name).is_dir() {
        return None;
    }
    let why = std::fs::read_to_string(note(&kept, name));
    let why = why.unwrap_or_else(|_| {
        let kept = kept.display();
        format!("its download hasn't begun (if it never does, check that {kept} can be written)")
    });
    if why == not_in_repository(&lock, name) {
        return Some(why);
    }
    Some(format!(
        "plugin `{name}` isn't on this machine yet: {why}. The running agent gets it by itself, and its skills work from the first turn after that"
    ))
}

/// Whether to fetch the plugin `name` now: it is missing, the repository may have it, and it
/// wasn't tried in the last [`TRY_AGAIN`].
pub(crate) fn due(home: &Path, name: &str) -> bool {
    let lock = lock();
    let kept = cache(home).join(&lock.commit);
    if !is_kebab_name(name) || kept.join(name).is_dir() {
        return false;
    }
    let note = note(&kept, name);
    let tried = std::fs::metadata(&note).and_then(|m| m.modified()).ok();
    let lately = tried.is_some_and(|at| at.elapsed().is_ok_and(|age| age < TRY_AGAIN));
    !lately && std::fs::read_to_string(note).ok() != Some(not_in_repository(&lock, name))
}

/// A plugin the agent names, from the pinned commit, or why it has none.
pub fn load_named(home: &Path, name: &str) -> Result<Plugin, String> {
    if let Some(why) = missing(home, name) {
        return Err(why);
    }
    let lock = lock();
    let root = cache(home).join(&lock.commit).join(name);
    let skills = load_skills_dir(&root.join("skills"), &Source::Plugin(name.into()))
        .map_err(|e| format!("plugin `{name}`: {e}"))?;
    Ok(Plugin {
        name: name.into(),
        version: lock.version,
        description: format!("From {}, at Desk's release", lock.repository),
        root,
        skills,
        mcp_servers: Vec::new(),
        hooks: None,
        contract: None,
    })
}

/// The pinned Desk as a plugin, or why this machine has none.
pub fn load(home: &Path) -> Result<Plugin, String> {
    let lock = lock();
    let root = pinned_root(home)
        .ok_or_else(|| format!("Desk {} is not on this machine yet", lock.version))?;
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

/// A server for the agent's own desk, one for each other desk that is on this machine and the
/// browser's, run from the Desk at `root`, which [`restore`] gets if it is gone when one starts.
pub(crate) fn servers(root: &Path, bundle: &Path) -> Vec<McpServerEntry> {
    let entry = |name: String, args: &[&Path]| McpServerEntry {
        name,
        transport: McpEntryTransport::Stdio {
            command: "node".into(),
            args: args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            env: Default::default(),
            cwd: Some(root.into()),
        },
        require_approval: false,
        sampling: false,
    };
    let boot = root.join("mcp/bootstrap.cjs");
    let mut servers: Vec<_> = desk_roots(bundle)
        .into_iter()
        .filter(|(_, folder)| folder.is_dir())
        .map(|(name, folder)| {
            let name = name.map_or_else(|| SERVER.into(), |name| format!("{SERVER}-{name}"));
            entry(name, &[&boot, Path::new("--root"), &folder])
        })
        .collect();
    // A desk somebody named `web` keeps its server.
    if servers.iter().all(|s| s.name != BROWSER) {
        servers.push(entry(BROWSER.into(), &[&root.join(BROWSER_PROGRAM)]));
    }
    servers
}

/// Whether `entry` runs Desk's browser from its own file, whatever it is called: it opens what the
/// person is signed in to, so only a turn with Family trust may use it.
pub(crate) fn is_browser(entry: &McpServerEntry) -> bool {
    match &entry.transport {
        McpEntryTransport::Stdio { args, .. } => args
            .iter()
            .any(|arg| Path::new(arg).ends_with(BROWSER_PROGRAM)),
        McpEntryTransport::Http { .. } => false,
    }
}

/// An agent's instructions: with how to use Desk only when Desk serves it a desk, since an
/// agent told to use tools it doesn't have goes looking for them.
pub(crate) fn instructions(servers: &[McpServerEntry]) -> Arc<str> {
    if !servers.iter().all(is_browser) {
        format!("{STATIC_INSTRUCTIONS} {PSYCHE} {CARDS}").into()
    } else {
        format!("{STATIC_INSTRUCTIONS} {PSYCHE}").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Daemon;
    use ouro_mind::prompt::turn_context_of;
    use std::fs;

    fn skill(dir: &Path, name: &str, body: &str) {
        fs::create_dir_all(dir.join(name)).unwrap();
        let text = format!("---\nname: {name}\ndescription: {body}\n---\n{body}\n");
        fs::write(dir.join(name).join("SKILL.md"), text).unwrap();
    }

    /// A home holding a copy of Desk under the tree this build pins.
    fn home_with_desk() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let root = root(home.path());
        skill(&root.join("skills"), "start-task", "from Desk");
        skill(&root.join("skills"), "mine", "from Desk");
        fs::write(root.join(STAMP), json!({"tree": lock().tree}).to_string()).unwrap();
        home
    }

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        }
    }

    #[test]
    fn a_card_written_by_any_patch_that_applies_is_known() {
        let card = "desk/home/picnic/task.md";
        for (patch, from) in [
            (
                format!(
                    "--- a/{card}\t2027-01-01\n+++ b/{card}\t2027-01-02\n@@ -1 +1 @@\n-a\n+b\n"
                ),
                None,
            ),
            (
                format!("--- /dev/null\n+++ \"b/{card}\"\n@@ -0,0 +1 @@\n+a\n"),
                None,
            ),
            (
                format!("*** Begin Patch\n*** Add File:{card}\n+a\n*** End Patch\n"),
                None,
            ),
            (
                format!(
                    "diff --git a/desk/home/boat/task.md b/{card}\nsimilarity index 100%\n\
                     rename from desk/home/boat/task.md\nrename to {card}\n"
                ),
                Some("boat".to_owned()),
            ),
        ] {
            let written = card_files_written(&call("apply_patch", json!({"patch": patch})));
            assert_eq!(written, [("picnic".to_owned(), from)], "{patch}");
        }
    }

    #[test]
    fn a_card_that_desk_gave_another_name_is_known_by_that_one() {
        let made = call("mcp__desk__task_create", json!({"slug": "picnic"}));
        let answer = r#"{"status": "created", "path": "home/picnic-2/task.md", "cards_already_there": [{"path": "home/picnic/task.md"}]}"#;
        let card = Some(("picnic-2".to_owned(), None));
        assert_eq!(card_answered(&made, answer), card);
        let refused = "task_create: `slug` is required";
        assert_eq!(card_answered(&made, refused), None);
    }

    fn agent(config: serde_json::Value) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent.json"), config.to_string()).unwrap();
        fs::create_dir_all(dir.path().join("desk")).unwrap();
        skill(&dir.path().join("skills"), "mine", "my own");
        dir
    }

    /// Whether the owner's turn is told to use Desk's tools, checked in the prompt it sends. A
    /// friend's never is.
    fn told_of_desk(daemon: &Daemon) -> bool {
        let told = |trust| {
            let mut turn = crate::TurnRequest::new("s", "hi");
            turn.trust = trust;
            let system = daemon.conversation_turn_config(&turn, "m").system;
            system.iter().any(|block| block.text.contains("mcp__desk"))
        };
        assert!(!told(ouro_core::Trust::Friend));
        assert!(daemon.instructions.contains(PSYCHE));
        told(ouro_core::Trust::Family)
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
        assert_eq!(server_names(&daemon), ["desk", "desk-ari", "desk-web"]);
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
            entries.iter().map(is_browser).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(
            args[1..],
            ["--root".to_string(), ari.path().display().to_string()]
        );

        // Somebody else's desk takes cards too.
        fs::remove_dir(bundle.path().join("desk")).unwrap();
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert_eq!(server_names(&daemon), ["desk-ari", "desk-web"]);
        assert!(told_of_desk(&daemon));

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
        assert_eq!(server_names(&daemon), ["desk", "desk-web"]);
        assert!(matches!(&entries[0].transport,
            McpEntryTransport::Stdio { command, .. } if command == "my-desk"));
    }

    #[test]
    fn public_friction_goes_only_to_the_broken_tools_queue_and_check_reads_its_claim() {
        use ouro_core::{ToolCall, ToolContext, Trust};
        use serde_json::Value;

        let home = home_with_desk();
        let desk = root(home.path());
        let factory = desk.join("mcp/src/factory");
        fs::create_dir_all(&factory).unwrap();
        fs::create_dir_all(desk.join("mcp/src/desk")).unwrap();
        fs::write(desk.join("mcp/package.json"), r#"{"type":"module"}"#).unwrap();
        fs::write(
            desk.join("mcp/src/desk/card-text.js"),
            "export const withoutFences = s => s",
        )
        .unwrap();
        fs::write(
            factory.join("kaizen-file.js"),
            "export const isGeneric = s => !s.includes('/home/')
            export const normalizeTitle = s => s.toLowerCase()
            export const rewritePrivate = s => ({text: s.replace('/Volumes/', '<path>')})",
        )
        .unwrap();
        fs::write(
            factory.join("tool-issue-file.js"),
            r#"
            import { appendFileSync } from "node:fs"
            export const OWNED_TOOLS = { ouroboros: "test/harness", desk: "test/cards" }
            export const toolIssueFingerprint = (tool, title) => tool + title
            export const ownedToolFor = name => Object.hasOwn(OWNED_TOOLS, name) ? name : null
            export async function fileToolIssue(env, {tool, title, body}) {
                appendFileSync("writes", JSON.stringify({tool, title, body}) + "\n")
                const repo = OWNED_TOOLS[tool]
                return {result:"filed", repo, url:`https://github.com/${repo}/issues/17`}
            }
        "#,
        )
        .unwrap();
        fs::write(factory.join("flush.js"), r#"
            import { readFileSync } from "node:fs"
            export const chooseAccount = async () => ({result:"account_found", account:"kit"})
            export const ghRunner = () => async args => {
                if (args[0] === "auth") return {code:0, stdout:"fixture"}
                if (args.includes("graphql")) return {code:0, stdout:JSON.stringify({data:{repository:{issue:{duplicateOf:null}}}})}
                const route = args.find(a => a.startsWith("repos/"))
                if (route.includes("/issues?")) return {code:0, stdout:""}
                const status = readFileSync("status", "utf8")
                if (status === "crash") process.exit(1)
                if (route.includes("/git/ref/")) {
                    const tip = readFileSync("tip", "utf8")
                    return tip.startsWith("gh:") ? {code:1, stdout:"", stderr:tip} : {code:0, stdout:JSON.stringify({object:{sha:tip}})}
                }
                if (route.includes("/comments") && readFileSync("comments", "utf8") === "refused") return {code:1, stdout:"", stderr:"refused"}
                if (route.includes("/commits?")) return {code:0, stdout:JSON.stringify([JSON.parse(readFileSync("commits"))])}
                if (route.includes("/pulls?")) return {code:0, stdout:JSON.stringify([[{
                    body:"Relates to #17", head:{repo:{full_name:"test/harness"},ref:"my-branch"}
                }]])}
                if (route.includes("/activity?")) return {code:0, stdout:readFileSync("activity", "utf8")}
                if (status === "gone") return {code:1, stdout:"", stderr:"gh: Not Found (HTTP 404)"}
                const data = route.includes("/comments") ? [JSON.parse(readFileSync("comments"))] : {state:status}
                return {code:0, stdout:JSON.stringify(data)}
            }
        "#).unwrap();
        let bundle = agent(json!({"name":"kit"}));
        let daemon = Daemon::open(bundle.path())
            .unwrap()
            .with_desk(Some(home.path().into()));
        let state = daemon.ensure_state().unwrap();
        state.arc.set_machine("here").unwrap();
        daemon.steering.look(("cli:kit", true), &[], (0, 1), true);
        let call_tool = |name: &str, input| {
            let out = state.base_tools.execute(
                &ToolCall {
                    id: "test".into(),
                    name: name.into(),
                    input,
                },
                &ToolContext {
                    bundle_id: "kit".into(),
                    session_id: "cli:kit".into(),
                    trust: Trust::Family,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                },
            );
            assert!(!out.is_error, "{}", out.content);
            serde_json::from_str::<Value>(&out.content).unwrap()
        };
        let call = |input| call_tool("report_friction", input);
        let report = json!({"component":"sense:reviews","severity":"high","symptom":"private chat",
            "check":null,"accept":" ",
            "evidence":"private path","board_title":"private label","suggested_fix":"private fix",
            "fingerprint":"private-key","public_title":"Reviews stop","public_body":"Restart leaves reviews pending."});
        fs::write(desk.join("comments"), "[]").unwrap();
        fs::write(desk.join("status"), "open").unwrap();
        fs::write(desk.join("tip"), "gh: Not Found (HTTP 404)").unwrap();
        for (field, value) in [
            ("public_body", json!(null)),
            ("public_title", json!(" ")),
            ("component", json!("habit:mine")),
            ("component", json!("mcp:outside")),
            ("public_body", json!("/home/kit/file")),
            ("public_body", json!("/Volumes/Kit Backup/file")),
            ("public_title", json!("Bearer exampleExample123")),
        ] {
            let mut partial = report.clone();
            partial[field] = value;
            let local = call(partial);
            assert_eq!(local["recorded"], true);
            assert_eq!(local["issue"]["result"], "not_filed", "{local}");
        }
        assert!(!desk.join("writes").exists());
        let first = call(report.clone());
        let url = "https://github.com/test/harness/issues/17";
        assert_eq!(first["issue"]["url"], url, "{first}");
        assert_eq!(first["issue"]["claim"], "unclaimed");
        let offer = first["offer"].as_str().unwrap();
        let check =
            || call(json!({"check":offer,"accept":"","public_title":null,"public_body":" "}));
        let claim = json!({"body":"Claimed\n\n<!-- ouro-claim: queue-worker -->\n<!-- ouro-drain-status -->",
            "created_at": ouro_arc::format_iso8601_utc(daemon.clock.now_ms())});
        let example = json!({"body":"Example:\n<!-- ouro-claim: someone -->\nNot a claim.",
            "created_at":claim["created_at"]});
        fs::write(desk.join("comments"), json!([example]).to_string()).unwrap();
        assert_eq!(check()["issue"]["claim"], "unclaimed");
        let indented = json!({"body":"Example:\n\n    <!-- ouro-claim: someone -->",
            "created_at":claim["created_at"]});
        fs::write(desk.join("comments"), json!([indented]).to_string()).unwrap();
        assert_eq!(check()["issue"]["claim"], "unclaimed");
        fs::write(desk.join("comments"), "refused").unwrap();
        let unsure = check();
        assert_eq!(unsure["issue"]["claim"], "unknown");
        assert_eq!(unsure["issue"]["open"], true, "the issue itself was read");
        fs::write(desk.join("comments"), json!([indented]).to_string()).unwrap();
        fs::write(desk.join("status"), "closed").unwrap();
        assert_eq!(check()["issue"]["claim"], "closed");
        fs::write(desk.join("status"), "gone").unwrap();
        assert_eq!(check()["issue"]["claim"], "gone");
        fs::write(desk.join("status"), "open").unwrap();
        let indented_release =
            json!({"body":"Example:\n\n    <!-- ouro-claim-release: queue-worker -->"});
        fs::write(
            desk.join("comments"),
            json!([claim, indented_release]).to_string(),
        )
        .unwrap();
        let checked = check();
        assert_eq!(checked["issue"]["claimed_by"], "queue-worker", "{checked}");
        assert_eq!(checked["ownership"], "unclaimed");
        let mut again = report.clone();
        again["public_title"] = json!("Reviews stall after a restart");
        let repeat = call(again);
        assert_eq!(repeat["issue"]["url"], url);
        assert_eq!(repeat["issue"]["result"], "known");
        assert_eq!(repeat["issue"]["claim"], "claimed");
        assert_eq!(
            repeat["occurrences"],
            first["occurrences"].as_u64().unwrap() + 1
        );
        let close = |status| {
            call_tool(
                "resolve_friction",
                json!({"fingerprints":[first["fingerprint"]],"status":status,"resolution":"see the issue"}),
            )
        };
        let mut quiet = report.clone();
        quiet["public_title"] = json!(null);
        assert_eq!(call(quiet.clone())["issue"]["url"], url);
        fs::write(desk.join("status"), "closed").unwrap();
        let ended = call(quiet.clone());
        assert!(
            ended["issue_url"].is_null() && ended["issue"]["url"].is_null(),
            "{ended}"
        );
        let ended = call(json!({"check":ended["offer"]}));
        assert!(
            ended["issue_url"].is_null() && ended["issue"].is_null(),
            "{ended}"
        );
        close("resolved");
        fs::write(desk.join("status"), "gone").unwrap();
        let unsure = call(quiet.clone());
        assert_eq!(unsure["issue"]["result"], "not_filed", "{unsure}");
        assert!(unsure["issue"]["note"].as_str().unwrap().contains(url));
        assert!(unsure["issue"]["url"].is_null());
        fs::write(desk.join("status"), "closed").unwrap();
        let alone = call(quiet.clone());
        assert_eq!(alone["issue"]["result"], "not_filed", "{alone}");
        assert!(alone["issue"]["url"].is_null());
        let alone = call(json!({"check":alone["offer"]}));
        assert!(
            alone["issue_url"].is_null() && alone["issue"].is_null(),
            "{alone}"
        );
        fs::write(desk.join("status"), "open").unwrap();
        let covered = call(quiet);
        assert_eq!(covered["issue"]["url"], url, "{covered}");
        assert_eq!(covered["issue"]["claim"], "claimed");
        assert_eq!(call(json!({"check":covered["offer"]}))["issue"]["url"], url);
        close("drained");
        let mut back = report.clone();
        back["public_title"] = json!("Reviews never resume");
        let back = call(back);
        assert_eq!(back["reopened"], true);
        assert_eq!(back["issue"]["result"], "known", "{back}");
        assert_eq!(back["issue"]["url"], url);
        let offer = back["offer"].as_str().unwrap();
        let check =
            || call(json!({"check":offer,"accept":"","public_title":null,"public_body":" "}));
        let release = json!({"body":"<!-- ouro-claim-release: queue-worker -->"});
        fs::write(desk.join("comments"), json!([claim, release]).to_string()).unwrap();
        assert_eq!(check()["issue"]["claim"], "unclaimed");
        let stale = json!({"body":claim["body"],"created_at":"2020-01-01T00:00:00Z"});
        fs::write(desk.join("comments"), json!([stale]).to_string()).unwrap();
        fs::write(desk.join("activity"), "[]").unwrap();
        assert_eq!(check()["issue"]["claim"], "unclaimed");
        fs::write(
            desk.join("activity"),
            json!([{"timestamp":claim["created_at"]}]).to_string(),
        )
        .unwrap();
        assert_eq!(check()["issue"]["claimed_by"], "queue-worker");
        // `gh ouro-pr` keeps newer claims as commits, newest first, and a later one can change or
        // take back an earlier one's words.
        fs::write(desk.join("comments"), "[]").unwrap();
        fs::write(desk.join("activity"), "[]").unwrap();
        let (one, two) = ("1".repeat(40), "2".repeat(40));
        let commit = |sha: &str, text: &str| json!({"sha":sha, "commit":{"message":text, "committer":{"date":claim["created_at"]}}});
        let commits = |list: &[serde_json::Value]| {
            fs::write(desk.join("tip"), &two).unwrap();
            fs::write(desk.join("commits"), json!(list).to_string()).unwrap();
        };
        let taken = commit(&one, "Claimed\n\n<!-- ouro-claim: git-worker -->");
        commits(std::slice::from_ref(&taken));
        assert_eq!(check()["issue"]["claimed_by"], "git-worker");
        let said = format!(
            "ouro-claim says {one}\nStill on it.\n\n<!-- ouro-claim: git-worker -->\n\nReady for review."
        );
        commits(&[commit(&two, &said), taken.clone()]);
        assert_eq!(check()["issue"]["claimed_by"], "git-worker");
        for over in [
            format!("ouro-claim withdraws {one}"),
            "Released\n\n<!-- ouro-claim-release: git-worker -->".into(),
        ] {
            commits(&[commit(&two, &over), taken.clone()]);
            assert_eq!(check()["issue"]["claim"], "unclaimed", "{over}");
        }
        // A release goes in a comment when Git can't be reached, and it is still the later word.
        commits(std::slice::from_ref(&taken));
        let freed = json!({"body":"<!-- ouro-claim-release: git-worker -->",
            "created_at": ouro_arc::format_iso8601_utc(daemon.clock.now_ms() + 60_000)});
        fs::write(desk.join("comments"), json!([freed]).to_string()).unwrap();
        assert_eq!(check()["issue"]["claim"], "unclaimed");
        fs::write(desk.join("comments"), "[]").unwrap();
        // Not being able to read them isn't the same as nobody having it.
        fs::write(desk.join("tip"), "gh: Forbidden (HTTP 403)").unwrap();
        assert_eq!(check()["issue"]["claim"], "unknown");
        fs::write(desk.join("tip"), "gh: Not Found (HTTP 404)").unwrap();
        fs::write(desk.join("comments"), "null").unwrap();
        let unknown = check();
        assert_eq!(unknown["issue"]["claim"], "unknown");
        assert_eq!(unknown["issue"]["url"], url);
        fs::write(desk.join("status"), "crash").unwrap();
        let other = call(
            json!({"component":"mcp:desk","severity":"low","symptom":"private note",
            "public_title":"Cards disappear","public_body":"Archived cards vanish on reload."}),
        );
        assert_eq!(
            other["issue"]["url"],
            "https://github.com/test/cards/issues/17"
        );
        assert_eq!(other["issue"]["result"], "filed");
        assert_eq!(other["issue"]["claim"], "unknown");
        let writes = fs::read_to_string(desk.join("writes")).unwrap();
        assert_eq!(writes.lines().count(), 2, "{writes}");
        assert!(!writes.contains("private"), "{writes}");
        assert_eq!(
            serde_json::from_str::<Value>(writes.lines().next().unwrap()).unwrap(),
            json!({"tool":"ouroboros","title":"Reviews stop","body":"Restart leaves reviews pending."})
        );
        fs::write(desk.join("status"), "open").unwrap();
        let concurrent = |title: &str| {
            call(json!({"component":"tool:chat_history","severity":"high",
            "symptom":"private concurrent problem","public_title":title,"public_body":"History stops loading."}))
        };
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| concurrent("History stalls"));
            let right = concurrent("History stops");
            (left.join().unwrap(), right)
        });
        assert_eq!(left["issue"]["url"], url);
        assert_eq!(right["issue"]["url"], url);
        assert_ne!(left["issue"]["result"], right["issue"]["result"]);
        let writes = fs::read_to_string(desk.join("writes")).unwrap();
        assert_eq!(writes.lines().count(), 3, "{writes}");
        fs::write(
            bundle.path().join("agent.json"),
            r#"{"name":"kit","desk":false}"#,
        )
        .unwrap();
        daemon.refresh_bundle();
        let disabled = call(
            json!({"component":"tool:shell","severity":"low","symptom":"private command",
            "public_title":"Shell hung","public_body":"Reproduce with a missing executable."}),
        );
        assert_eq!(disabled["issue"]["result"], "not_filed", "{disabled}");
        assert_eq!(fs::read_to_string(desk.join("writes")).unwrap(), writes);
    }

    /// A Desk whose filer posts through the runner it is given, as the real one does, to a GitHub
    /// kept in files: `mode` says how it answers a post, `issues` holds a line for each it took.
    fn home_with_github() -> (tempfile::TempDir, PathBuf) {
        let home = home_with_desk();
        let desk = root(home.path());
        let factory = desk.join("mcp/src/factory");
        fs::create_dir_all(&factory).unwrap();
        fs::create_dir_all(desk.join("mcp/src/desk")).unwrap();
        for (path, text) in [
            ("package.json", r#"{"type":"module"}"#),
            (
                "src/desk/card-text.js",
                "export const withoutFences = s => s",
            ),
            (
                "src/factory/kaizen-file.js",
                "export const isGeneric = () => true
                export const normalizeTitle = s => s.toLowerCase()
                export const rewritePrivate = text => ({text})",
            ),
            (
                "src/factory/tool-issue-file.js",
                r#"
                export const OWNED_TOOLS = { ouroboros: "test/harness" }
                export const toolIssueFingerprint = (tool, title) => tool + title
                export const ownedToolFor = name => Object.hasOwn(OWNED_TOOLS, name) ? name : null
                export async function fileToolIssue(env, {tool, title, body, runner}) {
                    const text = `${body} <!-- desk-tool-issue: ${tool + title} -->`
                    const args = ["api", "--method", "POST", `repos/${OWNED_TOOLS[tool]}/issues`, "--input", "-"]
                    const answer = await runner(args, {input: JSON.stringify({title, body: text})})
                    if (answer.noAccount) return {result:"not_filed", reason:"no_suitable_account"}
                    if (answer.timedOut) return {result:"not_filed", reason:"timeout"}
                    if (answer.code !== 0) return {result:"not_filed", reason:"http_error"}
                    return {result:"filed", url: JSON.parse(answer.stdout).html_url}
                }
                "#,
            ),
            (
                "src/factory/flush.js",
                r#"
                import { appendFileSync, existsSync, readFileSync } from "node:fs"
                const issues = () => existsSync("issues") ? readFileSync("issues", "utf8").trim().split("\n").map(l => JSON.parse(l)) : []
                export const chooseAccount = async () => ({result:"account_found", account:"kit"})
                export const ghRunner = () => async (args, options) => {
                    if (args[0] === "auth") return {code:0, stdout:"fixture", stderr:""}
                    if (args.includes("graphql")) return {code:0, stdout:JSON.stringify({data:{repository:{issue:{duplicateOf:null}}}})}
                    const route = args.find(a => a.startsWith("repos/"))
                    if (readFileSync("mode", "utf8") === "signed out") return {code:4, stdout:"", stderr:"run: gh auth login"}
                    if (readFileSync("mode", "utf8") === "hang") process.exit(1)
                    if (args.includes("POST")) {
                        const mode = readFileSync("mode", "utf8")
                        appendFileSync("posts", mode + "\n")
                        if (mode === "no account") return {code:0, noAccount:true, stdout:""}
                        const limit = "gh: You have exceeded a secondary rate limit (HTTP 403)"
                        if (mode === "refuse") return {code:1, stdout:"HTTP/2.0 403 Forbidden\nRetry-After: 1800\r\n\r\n{}", stderr:limit}
                        if (mode === "refuse without a time") return {code:1, stdout:"HTTP/2.0 403 Forbidden\n\r\n{}", stderr:limit}
                        if (mode === "reject") return {code:1, stdout:"HTTP/2.0 410 Gone\n\r\n{}", stderr:"gh: Issues has been disabled in this repository. (HTTP 410)"}
                        const {title, body} = JSON.parse(options.input)
                        const number = issues().length + 1
                        const issue = {number, title, body, state:"open", html_url:`https://github.com/test/harness/issues/${number}`,
                            created_at:new Date(Number(readFileSync("now", "utf8"))).toISOString()}
                        appendFileSync("issues", JSON.stringify(issue) + "\n")
                        if (mode === "lose the answer") return {code:null, stdout:"", stderr:"", timedOut:true}
                        return {code:0, stdout:`HTTP/2.0 201 Created\nServer: test\r\n\r\n${JSON.stringify(issue)}`, stderr:""}
                    }
                    if (route.includes("/comments")) return {code:0, stdout:"[[]]"}
                    const one = /issues\/(\d+)$/.exec(route)
                    if (one) return {code:0, stdout:JSON.stringify(issues()[one[1] - 1])}
                    const marker = /contains\("([^"]+)"\)/.exec(args.join(" "))[1]
                    const found = issues().filter(i => route.includes("state=all") || i.state === "open")
                    return {code:0, stderr:"", stdout:found.map(i => JSON.stringify({number:i.number, title:i.title,
                        url:i.html_url, created_at:i.created_at, marked:i.body.includes(marker), labelled:true})).join("\n")}
                }
                "#,
            ),
        ] {
            fs::write(desk.join("mcp").join(path), text).unwrap();
        }
        (home, desk)
    }

    #[test]
    fn a_report_github_refused_is_filed_later_and_gets_one_link() {
        use ouro_core::{Clock, ManualClock, ToolCall, ToolContext, Trust};
        use serde_json::Value;
        use std::sync::Arc;

        const MINUTE: u64 = 60_000;
        let (home, desk) = home_with_github();
        let bundle = agent(json!({"name":"kit"}));
        let clock = Arc::new(ManualClock::new(1_798_700_000_000));
        let start = || {
            let daemon = Daemon::open(bundle.path())
                .unwrap()
                .with_clock(clock.clone())
                .with_desk(Some(home.path().into()));
            daemon
                .ensure_state()
                .unwrap()
                .arc
                .set_machine("here")
                .unwrap();
            daemon.steering.look(("cli:kit", true), &[], (0, 1), true);
            daemon
        };
        let call = |daemon: &Daemon, name: &str, input: Value| {
            let out = daemon.ensure_state().unwrap().base_tools.execute(
                &ToolCall {
                    id: "test".into(),
                    name: name.into(),
                    input,
                },
                &ToolContext {
                    bundle_id: "kit".into(),
                    session_id: "cli:kit".into(),
                    trust: Trust::Family,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                },
            );
            assert!(!out.is_error, "{}", out.content);
            serde_json::from_str::<Value>(&out.content).unwrap()
        };
        let github = |mode: &str| {
            fs::write(desk.join("mode"), mode).unwrap();
            fs::write(desk.join("now"), clock.now_ms().to_string()).unwrap();
        };
        let lines = |file: &str| {
            let text = fs::read_to_string(desk.join(file)).unwrap_or_default();
            text.lines().map(str::to_owned).collect::<Vec<_>>()
        };
        let later = |daemon: &Daemon, minutes: u64| {
            clock.advance(minutes * MINUTE);
            fs::write(desk.join("now"), clock.now_ms().to_string()).unwrap();
            crate::hands::friction_issue::file_due(daemon);
        };
        let report = |title: &str, public: &str| {
            json!({"component":"tool:shell", "severity":"high", "symptom":format!("private {title}"),
                "public_title":public, "public_body":"A command stops halfway."})
        };
        let kept = |said: &Value| {
            let path = bundle.path().join(said["path"].as_str().unwrap());
            serde_json::from_str::<Value>(&fs::read_to_string(path).unwrap()).unwrap()
        };
        let mut daemon = start();

        // GitHub said to wait half an hour. Nobody is said to have it, and nothing goes out early,
        // not even when it is reported again.
        github("refuse");
        let refused = call(&daemon, "report_friction", report("one", "Shell stops"));
        assert_eq!(refused["issue"]["result"], "waiting", "{refused}");
        assert!(refused["issue"]["url"].is_null());
        assert_eq!(refused["ownership"], "unclaimed");
        let check = json!({"check":refused["offer"]});
        let checked = call(&daemon, "report_friction", check.clone());
        assert_eq!(checked["issue"]["result"], "waiting", "{checked}");
        github("take");
        let again = call(&daemon, "report_friction", report("one", "Shell halts"));
        assert_eq!(again["issue"]["result"], "waiting", "{again}");
        later(&daemon, 29);
        assert_eq!(lines("posts"), ["refuse"]);

        // It outlives the daemon, and ends as one issue with only the public words.
        drop(daemon);
        daemon = start();
        later(&daemon, 2);
        later(&daemon, 120);
        let issues = lines("issues");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(issues[0].contains("Shell stops") && !issues[0].contains("private"));
        let linked = call(&daemon, "report_friction", check);
        let url = "https://github.com/test/harness/issues/1";
        assert_eq!(linked["issue"]["url"], url, "{linked}");
        assert_eq!(kept(&refused)["offer"]["issue_url"], url);
        assert!(kept(&refused)["offer"]["filing"].is_null());

        // The post landed but its answer was lost, and the issue was even closed before the next try.
        github("lose the answer");
        let lost = call(&daemon, "report_friction", report("two", "Shell forgets"));
        assert_eq!(lost["issue"]["result"], "waiting", "{lost}");
        let text = fs::read_to_string(desk.join("issues")).unwrap();
        let closed = text.replace("\"state\":\"open\"", "\"state\":\"closed\"");
        fs::write(desk.join("issues"), closed).unwrap();
        github("take");
        later(&daemon, 2);
        assert_eq!(lines("issues").len(), 2);
        assert_eq!(
            kept(&lost)["offer"]["issue_url"],
            "https://github.com/test/harness/issues/2"
        );

        // Without a time from GitHub each wait is longer. Closing the report ends it.
        github("refuse without a time");
        let posts = lines("posts").len();
        let slow = call(&daemon, "report_friction", report("three", "Shell waits"));
        for (minutes, tries) in [(1, 2), (1, 2), (1, 3), (3, 3), (1, 4)] {
            later(&daemon, minutes);
            assert_eq!(lines("posts").len() - posts, tries, "after {minutes} more");
        }
        let close =
            json!({"fingerprints":[slow["fingerprint"]], "status":"resolved", "resolution":"gone"});
        call(&daemon, "resolve_friction", close);
        github("take");
        later(&daemon, 600);
        assert_eq!(lines("issues").len(), 2);

        // An issue that closed covers nothing, so the problem coming back is kept too, whatever
        // stopped it: here the filer died before it could read the old one.
        github("hang");
        let back = call(&daemon, "report_friction", report("one", "Shell stops"));
        assert_eq!(kept(&back)["offer"]["filing"]["tries"], 1, "{back}");
        github("refuse");
        later(&daemon, 2);
        assert_eq!(kept(&back)["linked_issue"], url);
        assert_eq!(kept(&back)["offer"]["filing"]["tries"], 2);
        // The limit is on the account: while it refuses one, the other isn't sent.
        let more = call(&daemon, "report_friction", report("five", "Shell naps"));
        assert_eq!(more["issue"]["result"], "waiting", "{more}");
        let posts = lines("posts").len();
        later(&daemon, 31);
        later(&daemon, 2);
        assert_eq!(lines("posts").len(), posts + 1);
        // A sign-in that is gone for a while loses nothing.
        for mode in ["signed out", "no account"] {
            github(mode);
            later(&daemon, 61);
        }
        assert_eq!(kept(&back)["offer"]["filing"]["title"], "Shell stops");
        github("take");
        later(&daemon, 120);
        assert_eq!(lines("issues").len(), 4);
        for said in [&back, &more] {
            assert!(kept(said)["offer"]["issue_url"].is_string());
        }

        // What GitHub will never take isn't kept.
        github("reject");
        let rejected = call(&daemon, "report_friction", report("four", "Shell sulks"));
        assert_eq!(rejected["issue"]["result"], "unknown", "{rejected}");
        assert!(kept(&rejected)["offer"]["filing"].is_null());
        github("take");
        later(&daemon, 600);
        assert_eq!(lines("issues").len(), 4);
    }

    #[test]
    fn a_desk_named_web_keeps_its_server() {
        let home = home_with_desk();
        let web = tempfile::tempdir().unwrap();
        let bundle = agent(json!({"name": "a", "desks": {"web": web.path()}}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        assert_eq!(server_names(&daemon), ["desk", "desk-web"]);
        assert!(!daemon.mcp_entries().0.iter().any(is_browser));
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
        let (url, mut pin) = desk_repo(dir.path());
        let tree = std::mem::replace(&mut pin.tree, "0".repeat(40));
        let cache = dir.path().join("cache");
        let left = || fs::read_dir(&cache).unwrap().count();

        let why = fetch_from(&url, &pin, &cache).unwrap_err();
        assert!(why.contains("but the lock pins 0000"), "{why}");
        assert_eq!(left(), 0, "a tree the lock doesn't pin is thrown away");

        pin.tree = tree;
        let desk = cache.join(&pin.commit).join("desk");
        // A copy cut off before its stamp was written is replaced.
        fs::create_dir_all(desk.join("half")).unwrap();
        fetch_from(&url, &pin, &cache).unwrap();
        assert!(desk.join("skills/start-task/SKILL.md").is_file());
        assert!(!desk.join("half").exists());
        assert_eq!(left(), 1);
        fetch_from("/no/such/repo", &pin, &cache).unwrap();

        // A plugin beside Desk comes from the same commit, once.
        let names = ["people-skills".to_string(), "people-skills".to_string()];
        fetch_plugins_from(&url, &pin, &cache, &names).unwrap();
        let kept = cache.join(&pin.commit).join("people-skills");
        assert!(kept.join("skills/listen/SKILL.md").is_file());
        fetch_plugins_from("/no/such/repo", &pin, &cache, &names).unwrap();
        let why = fetch_plugins_from(&url, &pin, &cache, &["no-such".into()]).unwrap_err();
        assert_eq!(why, not_in_repository(&pin, "no-such"));
        assert!(!note(&cache.join(&pin.commit), "people-skills").exists());
        fetch_plugins_from("/no/such/repo", &pin, &cache, &["later".into()]).unwrap_err();
        let failed = fs::read_to_string(note(&cache.join(&pin.commit), "later")).unwrap();
        assert!(failed.contains("`git fetch` failed"), "{failed}");
        assert_eq!(left(), 1);
    }

    #[test]
    fn a_copy_that_went_comes_back_whole_when_two_fetch_it_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (url, pin) = desk_repo(dir.path());
        let cache = dir.path().join("cache");
        let names = ["people-skills".to_string()];
        let release = cache.join(&pin.commit);
        for _ in 0..2 {
            std::thread::scope(|scope| {
                let start = || {
                    fetch_from(&url, &pin, &cache)
                        .and_then(|()| fetch_plugins_from(&url, &pin, &cache, &names))
                };
                let both = [scope.spawn(start), scope.spawn(start)];
                assert_eq!(both.map(|start| start.join().unwrap()), [Ok(()), Ok(())]);
            });
            assert!(release.join("desk/skills/start-task/SKILL.md").is_file());
            assert!(
                release
                    .join("people-skills/skills/listen/SKILL.md")
                    .is_file()
            );
            assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
            fs::remove_dir_all(&release).unwrap();
        }
    }

    #[test]
    fn a_release_goes_a_week_after_a_daemon_last_started_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path();
        for name in ["old", "new", ".fetch-1-0"] {
            fs::create_dir_all(cache.join(name).join("desk")).unwrap();
        }
        let now = SystemTime::now();
        clear_old(cache, "old", now);
        clear_old(cache, "new", now + KEPT / 2);
        assert_eq!(fs::read_dir(cache).unwrap().count(), 3);
        clear_old(cache, "new", now + KEPT * 2);
        let left: Vec<_> = fs::read_dir(cache).unwrap().flatten().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].file_name(), "new");
    }

    /// A repository with Desk and one more plugin, and the lock that pins it.
    fn desk_repo(dir: &Path) -> (String, Lock) {
        let repo = dir.join("desk-repo");
        skill(&repo.join("plugins/desk/skills"), "start-task", "from Desk");
        let beside = repo.join("plugins/people-skills/skills");
        skill(&beside, "listen", "from the plugin");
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
        let pin = Lock {
            repository: "ourostack/desk".into(),
            path: "plugins/desk".into(),
            version: "1.0.0".into(),
            commit: run(&["rev-parse", "HEAD"]),
            tree: run(&["rev-parse", "HEAD:plugins/desk"]),
        };
        (repo.to_string_lossy().into_owned(), pin)
    }

    #[test]
    fn a_named_plugin_comes_from_desks_commit_and_a_missing_one_says_why() {
        let home = home_with_desk();
        let at = root(home.path()).with_file_name("people-skills");
        skill(&at.join("skills"), "listen", "from the plugin");
        skill(&at.join("skills"), "mine", "from the plugin");
        let open = |config| {
            let bundle = agent(config);
            let daemon = Daemon::open(bundle.path()).unwrap();
            (daemon.with_desk(Some(home.path().into())), bundle)
        };
        let (daemon, _bundle) = open(json!({"name": "a"}));
        assert!(daemon.extensions().skills.get("listen").is_none());
        // It needs no Desk, and the agent's own skill still wins.
        let named = json!(["people-skills", "no-such", "../desk"]);
        let (daemon, _bundle) = open(json!({"name": "a", "desk": false, "plugins": named}));
        let had = daemon.extensions();
        assert!(had.skills.get("listen").is_some());
        assert_eq!(
            daemon.status().unwrap()["plugins"],
            json!(["people-skills"])
        );
        assert_eq!(had.skills.get("mine").unwrap().description, "my own");
        let problems = had.plugin_problems();
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("`no-such` isn't on this machine yet"));
        assert!(problems[1].contains("`../desk` can't be a plugin's name"));
    }

    #[test]
    fn a_plugin_named_while_the_daemon_runs_loads_from_the_next_turn_and_goes_with_its_name() {
        let home = home_with_desk();
        let at = root(home.path()).with_file_name("people-skills");
        skill(&at.join("skills"), "listen", "from the plugin");
        let bundle = agent(json!({"name": "a"}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        let name = |plugins: serde_json::Value| {
            let config = json!({"name": "a", "plugins": plugins}).to_string();
            fs::write(bundle.path().join("agent.json"), config).unwrap();
            daemon.refresh_bundle();
        };
        let has = |skill: &str| daemon.extensions().skills.get(skill).is_some();
        name(json!(["people-skills"]));
        assert!(has("listen"));
        name(json!([]));
        assert!(!has("listen"));
        assert!(has("start-task") && has("mine"));
    }

    #[test]
    fn a_plugin_this_machine_never_had_downloads_beside_the_turns_and_a_failure_is_told_and_retried()
     {
        use std::sync::mpsc::channel;
        let source = tempfile::tempdir().unwrap();
        let (url, pin) = desk_repo(source.path());
        // The repository stands in for the one this build pins.
        let release = move |home: &Path| cache(home).join(lock().commit);
        let home = home_with_desk();
        let bundle = agent(json!({"name": "a"}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let mut daemon = daemon.with_desk(Some(home.path().into()));
        let (go, wait) = channel::<bool>();
        let (tell, done) = channel();
        let (wait, tell) = (std::sync::Mutex::new(wait), std::sync::Mutex::new(tell));
        daemon.plugin_fetcher = Arc::new(move |home: &Path, names: &[String]| {
            let online = wait.lock().unwrap().recv().unwrap();
            let from = if online { &url } else { "/no/such/repo" };
            let fetched = tempfile::tempdir().unwrap();
            let got = fetch_plugins_from(from, &pin, fetched.path(), names);
            fs::create_dir_all(release(home)).unwrap();
            for entry in fs::read_dir(fetched.path().join(&pin.commit)).unwrap() {
                let entry = entry.unwrap();
                fs::rename(entry.path(), release(home).join(entry.file_name())).unwrap();
            }
            tell.lock().unwrap().send(()).unwrap();
            got
        });
        let has = || daemon.extensions().skills.get("listen").is_some();
        let settled = || {
            done.recv().unwrap();
            while Arc::strong_count(&daemon.plugin_fetcher) > 1 {
                std::thread::yield_now();
            }
            daemon.refresh_bundle();
        };
        let config = json!({"name": "a", "plugins": ["people-skills"]}).to_string();
        fs::write(bundle.path().join("agent.json"), config).unwrap();

        // The download hasn't ended: turns start all the same, with what they had, and none
        // starts another.
        daemon.refresh_bundle();
        daemon.refresh_bundle();
        assert!(!has() && daemon.extensions().skills.get("start-task").is_some());
        assert_eq!(Arc::strong_count(&daemon.plugin_fetcher), 2);

        go.send(false).unwrap();
        settled();
        let problems = daemon.extensions().plugin_problems();
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("`git fetch` failed"), "{problems:?}");
        let doctor = daemon.doctor();
        assert_eq!(doctor["plugin_diagnostics"], json!(problems));
        let named = |d: &serde_json::Value| d["message"] == json!(problems[0]);
        assert!(doctor["diagnostics"].as_array().unwrap().iter().any(named));
        assert!(!doctor.to_string().contains("restart"), "{doctor}");

        // Tried again once a while has passed, and not before.
        assert_eq!(Arc::strong_count(&daemon.plugin_fetcher), 1);
        let note = note(root(home.path()).parent().unwrap(), "people-skills");
        let earlier = SystemTime::now() - TRY_AGAIN;
        fs::File::options()
            .write(true)
            .open(&note)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        daemon.refresh_bundle();
        let running = daemon.versions.latest();
        go.send(true).unwrap();
        settled();
        assert!(has());
        assert!(
            running.extensions.skills.get("listen").is_none(),
            "a running turn keeps its own"
        );
        assert!(daemon.extensions().plugin_problems().is_empty());
    }

    #[test]
    fn a_broken_named_plugin_works_from_the_turn_after_its_repair() {
        let home = home_with_desk();
        let at = root(home.path()).with_file_name("people-skills");
        skill(&at.join("skills"), "listen", "from the plugin");
        let file = at.join("skills/listen/SKILL.md");
        let good = fs::read(&file).unwrap();
        fs::write(&file, "no frontmatter").unwrap();
        let bundle = agent(json!({"name": "a", "plugins": ["people-skills"]}));
        let daemon = Daemon::open(bundle.path()).unwrap();
        let mut daemon = daemon.with_desk(Some(home.path().into()));
        // Nothing is downloaded here: the test puts the copy back itself.
        daemon.plugin_fetcher = Arc::new(|_: &Path, _: &[String]| Ok(()));
        let has = || daemon.extensions().skills.get("listen").is_some();
        daemon.refresh_bundle();
        assert!(!has());
        assert_eq!(daemon.extensions().plugin_problems().len(), 1);

        // What doctor advises: with its folder gone it counts as missing, which downloads it.
        fs::remove_dir_all(&at).unwrap();
        daemon.refresh_bundle();
        let problems = daemon.extensions().plugin_problems();
        assert!(
            problems[0].contains("isn't on this machine yet"),
            "{problems:?}"
        );
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, good).unwrap();
        daemon.refresh_bundle();
        assert!(has() && daemon.extensions().plugin_problems().is_empty());

        // One that loaded and then lost its folder is missing too, so it is downloaded again.
        fs::remove_dir_all(&at).unwrap();
        daemon.refresh_bundle();
        assert_eq!(daemon.extensions().absent.len(), 1);
        assert!(daemon.extensions().skills.get("start-task").is_some());
    }

    #[test]
    fn a_name_the_repository_lacks_is_told_plainly_and_not_fetched_again() {
        let home = tempfile::tempdir().unwrap();
        let kept = cache(home.path()).join(lock().commit);
        fs::create_dir_all(&kept).unwrap();
        assert!(due(home.path(), "no-such"));
        assert!(!due(home.path(), "../desk"));
        let note = note(&kept, "no-such");
        fs::write(&note, not_in_repository(&lock(), "no-such")).unwrap();
        let earlier = SystemTime::now() - TRY_AGAIN * 2;
        fs::File::options()
            .write(true)
            .open(&note)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        assert!(!due(home.path(), "no-such"));
        let why = missing(home.path(), "no-such").unwrap();
        assert!(
            why.contains("has no plugin `no-such`") && !why.contains("restart"),
            "{why}"
        );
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
        // Its server gets the copy when it starts.
        assert!(told_of_desk(&daemon));
        assert_eq!(server_names(&daemon), ["desk", "desk-web"]);
    }

    #[test]
    fn installed_skills_are_ready_before_cache_bookkeeping() {
        let home = home_with_desk();
        let release = root(home.path()).parent().unwrap().to_owned();
        skill(&release.join("rail/skills"), "train-times", "from rail");
        let used = release.join(USED);
        let mut ready = false;
        fetch(home.path(), true, &["rail".into()], |result| {
            result.unwrap();
            assert!(!used.exists());
            ready = true;
        });
        assert!(ready && used.is_file());
    }

    #[test]
    fn desk_that_comes_back_while_the_daemon_runs_brings_its_skills() {
        let home = home_with_desk();
        let away = home.path().join("away");
        fs::rename(root(home.path()), &away).unwrap();
        let lane = json!({"provider": "synthetic", "model": "m"});
        // Any server of Desk's would download the real one when the turn starts it. So the agent has
        // no desk of its own, and names another program as its browser's server.
        let servers = json!({BROWSER: {"command": "my-browser"}});
        let bundle =
            agent(json!({"name": "a", "outward": lane, "inner": lane, "mcpServers": servers}));
        fs::remove_dir(bundle.path().join("desk")).unwrap();
        let daemon = Daemon::open(bundle.path()).unwrap();
        let daemon = daemon.with_desk(Some(home.path().into()));
        let has = || daemon.extensions().skills.get("start-task").is_some();
        daemon.refresh_bundle();
        assert!(!has());
        let turn = crate::TurnRequest::new("s", "hi");
        let system = || daemon.conversation_turn_config(&turn, "m").system;
        let before = system();
        daemon.run_turn(&turn, &crate::SyntheticModel).unwrap();
        fs::rename(&away, root(home.path())).unwrap();
        daemon.run_turn(&turn, &crate::SyntheticModel).unwrap();
        assert!(has());

        // The conversation keeps the prompt it is cached under and is told of them in its next
        // message. A sub-agent starts afresh, with all of them in its instructions.
        assert_eq!(system(), before);
        let line = "\n- start-task: from Desk";
        let history = daemon.load_history("s").unwrap();
        let blocks = history.iter().filter_map(turn_context_of);
        let told: Vec<bool> = blocks.map(|block| block.contains(line)).collect();
        assert_eq!(told, [false, true]);
        let parent = daemon.conversation_turn_config(&turn, "m");
        let child = daemon.subagent_turn_config(&turn, &parent, "").system;
        assert!(child[0].text.contains(line), "{child:?}");
    }
}
