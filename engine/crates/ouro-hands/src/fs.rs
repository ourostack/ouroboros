//! Filesystem tools on the workspace: `read_file`, `write_file`, `edit_file`, `glob` and `grep`.
//! A Family turn may also name any other file on the machine, as its shell can. Below that, a path
//! that resolves (through `..` or a symlink) outside the root is refused before anything is touched.

use crate::plain::{self, How};
use crate::{diagnose, grep, text};
use ouro_arc::{ArcStore, MadeFor, ScheduledTask, not_live_db};
use ouro_core::outside::Words;
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs::Permissions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const MAX_RESULTS: usize = 500;
/// Files one directory walk visits before it stops.
const MAX_WALK_FILES: usize = 50_000;
/// Lines `read_file` shows when the call names no end.
const DEFAULT_READ_LINES: i64 = 2_000;
/// Bytes of numbered lines one `read_file` call returns, unless it says where to stop and the chat
/// has room for more.
const MAX_READ_OUTPUT_BYTES: usize = 64 * 1024;
/// The largest file `read_file` pages through, and `grep` searches when it is named as `path`.
pub(crate) const MAX_SCAN_BYTES: u64 = 256 << 20;
/// Files with the asked-for name suggested when a path does not exist.
const SAME_NAME_SUGGESTIONS: usize = 5;

pub struct FsTools {
    place: Place,
}

/// `path` with `.` and `..` resolved by name alone, before any symlink is followed.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// What in a bundle decides trust, runs as code, or is loaded as instructions into a Family turn.
/// Below Family it can be read but not written, or a guest could act as the owner.
const OWNERS: [&str; 14] = [
    ".git",
    "a2a",
    "agent.json",
    "arc",
    "friends",
    "habits",
    "hooks.json",
    "plugins",
    "psyche",
    "senses",
    "skills",
    "state",
    "tools",
    "vault",
];

/// All that a guest's turn may open, list or search in a bundle, besides the files sent in its own
/// chat and its [`Place::temp`]. An agent makes folders the engine has never heard of, so this names
/// what is shared, never what is private.
const SHARED: &str = "skills";

/// How the name of the flag that opens a folder begins.
const OPEN: &str = "open-folder:";
/// Says who the turn that makes a call runs for, when that is known.
pub type RunsFor = Arc<dyn Fn(&ToolContext) -> Option<MadeFor> + Send + Sync>;

/// Says whether another agent began the turn that makes a call in its own name.
pub type InOwnName = Arc<dyn Fn(&ToolContext) -> bool + Send + Sync>;

/// Where a tool set works: `root`, the workspace, and the agent's `bundle`. They are one folder,
/// except in an editor's session, whose workspace is the repository it has open. `store` says
/// which files were sent in which chat; without one, a guest opens none of them.
#[derive(Clone)]
pub struct Place {
    pub(crate) root: PathBuf,
    /// The real folder `root` was at the start.
    real: PathBuf,
    bundle: PathBuf,
    store: Option<Arc<ArcStore>>,
    habit_origin: Option<ouro_arc::HabitOrigin>,
    runs_for: Option<RunsFor>,
    in_own_name: Option<InOwnName>,
}

impl<P: Into<PathBuf>> From<P> for Place {
    fn from(root: P) -> Self {
        let root = root.into();
        Self::new(root.clone(), root, None)
    }
}

impl Place {
    pub fn new(
        root: impl Into<PathBuf>,
        bundle: impl Into<PathBuf>,
        store: Option<Arc<ArcStore>>,
    ) -> Self {
        let root = root.into();
        Self {
            real: root.canonicalize().unwrap_or(root.clone()),
            root,
            bundle: bundle.into(),
            store,
            habit_origin: None,
            runs_for: None,
            in_own_name: None,
        }
    }

    /// Tells apart the people another agent asks for in one chat.
    pub fn with_runs_for(mut self, runs_for: RunsFor) -> Self {
        self.runs_for = Some(runs_for);
        self
    }

    /// Knows an agent's own turn even when the agent has no friend record, so that
    /// [`Self::runs_for`] can't name it.
    pub fn with_in_own_name(mut self, in_own_name: InOwnName) -> Self {
        self.in_own_name = Some(in_own_name);
        self
    }

    /// Who `ctx`'s turn runs for, when that is known.
    pub(crate) fn runs_for(&self, ctx: &ToolContext) -> Option<MadeFor> {
        self.runs_for.as_ref()?(ctx)
    }

    pub fn with_habit_origin(mut self, origin: Option<ouro_arc::HabitOrigin>) -> Self {
        self.habit_origin = origin;
        self
    }

    /// Whether `path` is a habit's file, however its folder is spelled: most Macs ignore case, and
    /// an editor's session gives the bundle's path as the person typed it.
    pub(crate) fn is_habit(&self, path: &Path) -> bool {
        if self.store.is_none() && self.habit_origin.is_none() {
            return false;
        }
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            return false;
        };
        if ouro_arc::is_operational_habit_file(file) || path.is_symlink() {
            return false;
        }
        let habits = self.bundle().join("habits");
        let Some(dir) = path.parent().filter(|_| !habits.is_symlink()) else {
            return false;
        };
        match (dir.canonicalize(), habits.canonicalize()) {
            (Ok(dir), Ok(habits)) => dir == habits,
            // The first habit's folder isn't there yet.
            _ => {
                let above = dir.parent().and_then(|p| p.canonicalize().ok());
                // The new folder will be `habits` where the disk usually ignores case.
                let named = dir.file_name().is_some_and(|name| {
                    if cfg!(any(target_os = "macos", windows)) {
                        name.eq_ignore_ascii_case("habits")
                    } else {
                        name == "habits"
                    }
                });
                named && above == Some(self.bundle())
            }
        }
    }

    pub(crate) fn for_write(
        &self,
        path: &Path,
        text: String,
        previous: Option<&str>,
    ) -> Result<String, String> {
        if !self.is_habit(path) {
            return Ok(text);
        }
        if previous.is_some_and(|p| ouro_arc::cuts_habit_header(p, &text)) {
            return Err(
                "this would leave the habit's header open; keep its closing `---` line".into(),
            );
        }
        Ok(ouro_arc::with_habit_origin(&text, previous, self.habit_origin.as_ref()).into_owned())
    }

    /// The workspace's real path. Below Family it must still be the folder it was at the start.
    pub(crate) fn root(&self, trust: Trust) -> Result<PathBuf, String> {
        match self.root.canonicalize() {
            Ok(real) if trust == Trust::Family || real == self.real => Ok(real),
            Ok(_) => Err(format!(
                "a link now leads `{}`, the workspace, to another folder than at the start, so nothing was opened. Fix: have the owner put the folder back, or start again if the change was theirs",
                self.root.display()
            )),
            Err(e) => Err(format!("workspace root is unavailable: {e}")),
        }
    }

    fn bundle(&self) -> PathBuf {
        self.bundle.canonicalize().unwrap_or(self.bundle.clone())
    }

    /// The agent's bundle as it was given, whose folder name is the agent's.
    pub(crate) fn bundle_path(&self) -> &Path {
        &self.bundle
    }

    /// Whether this is an editor's session in a folder other than the bundle itself, where one works
    /// as a chat does.
    pub(crate) fn is_editors(&self) -> bool {
        self.real != self.bundle()
    }

    /// Where in the bundle `path`, an absolute one, is.
    fn within(&self, path: &Path) -> Option<PathBuf> {
        let real = path.canonicalize().unwrap_or_else(|_| path.into());
        Some(real.strip_prefix(self.bundle()).ok()?.into())
    }

    /// What in the bundle's top folder `path`, an absolute one, is or is inside.
    fn top(&self, path: &Path) -> Option<String> {
        let rel = self.within(path)?;
        Some(rel.iter().next()?.to_string_lossy().into())
    }

    /// Whether `path` is one of the bundle's [`OWNERS`]. Names are compared without case, since a new
    /// `Hooks.json` is `hooks.json` on most Macs.
    fn is_owners(&self, path: &Path) -> bool {
        self.top_folded(path)
            .is_some_and(|t| OWNERS.contains(&t.as_str()))
    }

    /// Whether `path` is in the agent's description of itself.
    fn is_psyche(&self, path: &Path) -> bool {
        self.top_folded(path).as_deref() == Some("psyche")
    }

    /// [`Place::top`] with its case folded.
    fn top_folded(&self, path: &Path) -> Option<String> {
        self.top(path).map(|t| t.to_uppercase().to_lowercase())
    }

    /// Whether `ctx`'s turn, one below Family, must leave `path` as it is. For a guest's that is
    /// the whole bundle, open folders too.
    fn is_fixed(&self, ctx: &ToolContext, path: &Path) -> bool {
        self.is_owners(path) || ctx.trust.is_guest() && self.top(path).is_some()
    }

    /// Whether a guest's turn must not know of `path`: it is in the bundle, and neither [`SHARED`]
    /// with guests nor open to the chat of `ctx`'s turn, or it is a repository's `.git`.
    fn is_private(&self, ctx: &ToolContext, path: &Path) -> bool {
        let Some(rel) = self.within(path) else {
            return false;
        };
        let top = rel.iter().next().map(|t| t.to_string_lossy());
        top.is_some_and(|t| t != SHARED && !self.is_open(&t, &self.chat(ctx)))
            || rel.iter().any(is_git)
    }

    /// The flag that says `folder` is open to `chat`. It holds when the folder was made and, but on
    /// Windows, its number on the disk, so a new one of the same name isn't open; `None` when there
    /// is no such folder, or nothing says when. An archive can restore the time, not the number.
    fn opened(&self, folder: &str, chat: &str) -> Option<String> {
        let found = self.bundle().join(folder).symlink_metadata().ok()?;
        let made = found.created().ok()?;
        let made = made.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        #[cfg(unix)]
        let made = format!("{made}-{}", std::os::unix::fs::MetadataExt::ino(&found));
        let made = made.to_string();
        Some(format!("{OPEN}{}", json!([folder, chat, made])))
    }

    fn is_open(&self, folder: &str, chat: &str) -> bool {
        let flag = self.opened(folder, chat).zip(self.store.as_ref());
        flag.is_some_and(|(flag, store)| store.flag(&flag).is_ok_and(|open| open))
    }

    /// Every folder of the bundle that is open, and the chat it is open to.
    pub fn all_open(&self) -> Result<Vec<(String, String)>, String> {
        let flags = self.store.as_ref().map(|s| s.flags_with(OPEN)).transpose();
        let mut open = Vec::new();
        for flag in flags.map_err(|e| e.to_string())?.unwrap_or_default() {
            let named = serde_json::from_str::<(String, String, String)>(&flag[OPEN.len()..]);
            if let Ok((folder, chat, _)) = named
                && self.opened(&folder, &chat) == Some(flag)
            {
                open.push((folder, chat));
            }
        }
        Ok(open)
    }

    /// The bundle's folders that guests in `chat` can read.
    fn open_to(&self, chat: &str) -> Vec<String> {
        let open = self.all_open().unwrap_or_default().into_iter();
        let open = open.filter(|(_, to)| to == chat);
        let mut open: Vec<_> = open.map(|(folder, _)| folder).collect();
        open.push(SHARED.into());
        open.sort();
        open
    }

    /// Opens the bundle's `folder` to guests in `chat`, or closes it. Returns its real name, and
    /// what they can read then. Nothing of the owner's opens, nor `desk`, the agent's own notes.
    pub fn open(
        &self,
        folder: &str,
        chat: &str,
        open: bool,
        now_ms: u64,
    ) -> Result<(String, Vec<String>), String> {
        let folder = folder.trim().trim_start_matches("./").trim_end_matches('/');
        let path = self.bundle().join(folder);
        // The folder's real name: `Site` is `site` on most Macs. A link has the name of what it
        // leads to.
        let is_folder = path.symlink_metadata().is_ok_and(|m| m.is_dir());
        let is_top = !folder.is_empty() && Path::new(folder).components().count() == 1;
        let name = self.top(&path).filter(|_| is_top && is_folder);
        let name = name.ok_or_else(|| {
            format!(
                "`{folder}` is not a folder at the top of your bundle, so it is open to no one on this machine. Fix: name one there, like `site`; it opens whole."
            )
        })?;
        if name == SHARED {
            return Err(format!("`{SHARED}` is open to every chat, always."));
        }
        if self.is_owners(&path) || name.eq_ignore_ascii_case("desk") {
            return Err(format!(
                "`{name}` opens to no one: it holds what only the owner may see or change, or your own notes. Fix: put what this chat needs in a folder of its own and open that."
            ));
        }
        let store = self.store.as_ref().ok_or("the store is not open")?;
        let flag = self.opened(&name, chat).ok_or_else(|| {
            format!("this disk doesn't say when `{name}` was made, so it can't be opened")
        })?;
        store
            .set_flag(&flag, open, now_ms)
            .map_err(|e| e.to_string())?;
        let now = self.open_to(chat);
        Ok((name, now))
    }

    /// Whether a new file at `path` gets a checkout's usual modes, as one a shell command makes
    /// does (#3610). An agent's own files keep the daemon's umask, but for a checkout among them.
    pub(crate) fn is_shareable(&self, path: &Path) -> bool {
        // The file isn't there yet, and nor may its folder be.
        let Some(there) = path.ancestors().skip(1).find(|dir| dir.is_dir()) else {
            return false;
        };
        // Where `..` leads from a folder that isn't there can't be told.
        let missing = path.strip_prefix(there).unwrap_or(path);
        if missing
            .components()
            .any(|part| part == Component::ParentDir)
        {
            return false;
        }
        let Ok(there) = there.canonicalize() else {
            return false;
        };
        let own = self.bundle();
        // A repository of the whole home folder, or of all its agents, isn't a project.
        let home = std::env::home_dir().and_then(|home| home.canonicalize().ok());
        let agents = home.as_ref().map(|home| home.join("AgentBundles"));
        let agents = agents.and_then(|agents| agents.canonicalize().ok());
        let is_checkout = |dir: &Path| {
            let is_project = ![home.as_deref(), agents.as_deref()].contains(&Some(dir));
            is_project && dir.join(".git").exists()
        };
        let in_state = |bundle: &Path| {
            let state = bundle.join("state");
            there.starts_with(state.canonicalize().unwrap_or(state))
        };
        if in_state(&own) {
            return false;
        }
        // This agent's bundle or another's. One in a checkout with no state or repository of its own,
        // such as `SerpentGuide.ouro`, is shipped by that project.
        let is_agents = |dir: &&Path| {
            let is_bundle = dir.extension().is_some_and(|e| e == "ouro");
            let is_shipped = || {
                !dir.join("state").exists()
                    && !is_checkout(dir)
                    && dir.ancestors().skip(1).any(is_checkout)
            };
            *dir == own || is_bundle && !is_shipped()
        };
        if let Some(bundle) = there.ancestors().find(is_agents) {
            let mut inside = there.ancestors().take_while(|dir| *dir != bundle);
            return !in_state(bundle) && inside.any(is_checkout);
        }
        // What the bundle links to is the agent's own too, such as a diary on another disk, unless
        // it's in a checkout. A repository around the bundle itself isn't one.
        let entries = std::fs::read_dir(&own).into_iter().flatten().flatten();
        let links = entries.map(|e| e.path()).filter(|p| p.is_symlink());
        let mut targets = links.filter_map(|link| link.canonicalize().ok());
        let mut around = there.ancestors().take_while(|dir| !own.starts_with(dir));
        !targets.any(|target| there.starts_with(target)) || around.any(is_checkout)
    }

    /// Makes the file about to be written at `path` when it is missing and gets a checkout's usual
    /// modes. One of the agent's own files is left to the write.
    fn make(&self, path: &Path, trust: Trust) -> std::io::Result<()> {
        if !self.is_shareable(path) {
            return Ok(());
        }
        plain::make(path, trust, true, false)
    }

    /// Replaces what `path` holds, making it when it is missing. It gets `mode`, or without one
    /// keeps its own or gets a new file's.
    pub(crate) fn replace(
        &self,
        path: &Path,
        trust: Trust,
        content: &[u8],
        mode: Option<&Permissions>,
    ) -> std::io::Result<()> {
        let Some(mode) = mode else {
            self.make(path, trust)?;
            return plain::replace(path, trust, content);
        };
        plain::make(path, trust, self.is_shareable(path), true)?;
        let mut file = plain::open(path, trust, How::Replace)?;
        // Before the content is in it. Best effort: a disk that keeps no modes still keeps the file.
        let _ = file.set_permissions(mode.clone());
        file.write_all(content)
    }

    /// The chat of `ctx`'s turn. For a guest's that is where the person it runs for asked, which a
    /// job, a sub-agent or a command started again keeps.
    fn chat(&self, ctx: &ToolContext) -> String {
        let by = self.runs_for(ctx).filter(|_| ctx.trust.is_guest());
        by.map_or_else(|| chat_of(self.store.as_deref(), ctx), |by| by.chat)
    }

    /// Where `ctx`'s turn keeps temporary files. Each chat with a guest has its own, and so has each
    /// person another agent asks for, since what one person's work leaves there is theirs.
    pub(crate) fn temp(&self, ctx: &ToolContext) -> PathBuf {
        let state = self.bundle().join("state");
        let temp = state.canonicalize().unwrap_or(state).join("tmp");
        if !ctx.trust.is_guest() {
            return temp;
        }
        temp.join(self.guest_name(ctx, self.runs_for(ctx).as_ref()))
    }

    /// What names the work of a guest's turn that runs for `by`: its chat, and who in it another
    /// agent asks for, if one does.
    pub(crate) fn guest_name(&self, ctx: &ToolContext, by: Option<&MadeFor>) -> String {
        let chat = self.chat(ctx);
        match by.filter(|by| by.agent.is_some()) {
            Some(by) => chat_folder(&format!("{chat}\0{}", by.whose)),
            None => chat_folder(&chat),
        }
    }

    /// What a walk leaves out of `ctx`'s turn: for a guest, the bundle's private files.
    fn hidden(&self, ctx: &ToolContext) -> Vec<PathBuf> {
        let entries = ctx
            .trust
            .is_guest()
            .then(|| std::fs::read_dir(self.bundle()));
        let entries = entries.into_iter().flatten().flatten().flatten();
        let paths = entries.map(|e| e.path());
        paths.filter(|p| self.is_private(ctx, p)).collect()
    }

    /// The files people sent in the chat of `ctx`'s turn. One another agent sent on for somebody is
    /// there only in turns for them and in the agent's own.
    fn sent_here(&self, ctx: &ToolContext) -> Vec<PathBuf> {
        let chat = self.chat(ctx);
        let by = self.runs_for(ctx);
        let itself = match &by {
            Some(by) => by.agent.is_none(),
            None => self.in_own_name.as_ref().is_some_and(|own| own(ctx)),
        };
        // Less the trust it starts with.
        let whose = by.and_then(|by| {
            let whose: Vec<Value> = serde_json::from_str(&by.whose).ok()?;
            Some(Value::Array(whose.into_iter().skip(1).collect()))
        });
        let sent = self.store.as_ref().map(|s| s.files_sent_in(&chat));
        let sent = sent.and_then(Result::ok).unwrap_or_default();
        let state = self.bundle().join("state");
        let theirs = sent
            .iter()
            .filter(|(_, sent_for)| sent_for.is_none() || itself || *sent_for == whose);
        let real = theirs.filter_map(|(p, _)| p.canonicalize().ok());
        real.filter(|p| p.starts_with(&state) && p.is_file())
            .collect()
    }

    /// What a sandboxed command in `ctx`'s turn may read. A guest's command reads the workspace
    /// less the bundle's private files, and the files sent in its chat. The second list is of the
    /// open folders with a `.git` somewhere in them, which it may only list.
    pub(crate) fn readable(&self, ctx: &ToolContext) -> (Vec<PathBuf>, Vec<PathBuf>) {
        if !ctx.trust.is_guest() {
            return (vec![self.real.clone()], Vec::new());
        }
        let bundle = self.bundle();
        let mut git = Vec::new();
        for folder in self.open_to(&self.chat(ctx)) {
            git_folders(&bundle.join(folder), &mut git);
        }
        let mut found = self.less(|p| self.is_private(ctx, p), &git);
        found.extend(self.sent_here(ctx));
        let above = git.iter().flat_map(|g| g.ancestors().skip(1));
        let above = above.filter(|a| *a != bundle && a.starts_with(&bundle));
        (found, above.map(Path::to_path_buf).collect())
    }

    /// What a sandboxed command in `ctx`'s turn may write: the workspace, less the bundle's
    /// [`OWNERS`], and for a guest less the whole bundle.
    /// In an editor's session the workspace is the owner's, and a sandbox can't tell a repository's
    /// own files from the rest, so a command writes nothing there: the file tools do.
    pub(crate) fn writable(&self, ctx: &ToolContext) -> Vec<PathBuf> {
        if self.is_editors() {
            return Vec::new();
        }
        self.less(|p| self.is_fixed(ctx, p), &[])
    }

    /// The workspace less what in the bundle is `held` out. A sandbox only ever allows, so a folder
    /// that holds any of it, the bundle or one of `inside`, is granted entry by entry.
    fn less(&self, held: impl Fn(&Path) -> bool, inside: &[PathBuf]) -> Vec<PathBuf> {
        let bundle = self.bundle();
        let mut found = Vec::new();
        let mut open = vec![self.real.clone()];
        while let Some(path) = open.pop() {
            if held(&path) {
                continue;
            }
            if bundle.starts_with(&path) || inside.iter().any(|p| p.starts_with(&path)) {
                let entries = std::fs::read_dir(&path).into_iter().flatten().flatten();
                // A link could lead back to what is held out.
                let real = entries.filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink()));
                open.extend(real.map(|e| e.path()));
            } else {
                found.push(path);
            }
        }
        found
    }
}

/// The name of `chat`'s temporary folder, which its guests' background jobs carry too.
pub(crate) fn chat_folder(chat: &str) -> String {
    let digest = Sha256::digest(chat);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The chat `ctx`'s turn is in: the one that started it, or that scheduled its task.
pub fn chat_of(store: Option<&ArcStore>, ctx: &ToolContext) -> String {
    let started = ctx.starting_session();
    let task = started.strip_prefix("scheduled:").zip(store);
    let task = task.and_then(|(id, store)| store.get_scheduled_task(id).ok()?);
    let made_in = task.and_then(|task| made_in(&task.body).map(String::from));
    made_in.unwrap_or_else(|| started.into())
}

/// The chat `task` was made in. A guest's can be made by a job or a sub-agent, in a session of its
/// own, for somebody who asked in a chat.
pub fn made_in(task: &ScheduledTask) -> Option<&str> {
    let trust = task.trust.as_deref().and_then(Trust::parse);
    let by = task.made_for.as_ref();
    let by = by.filter(|_| trust.is_some_and(Trust::is_guest));
    by.map(|by| by.chat.as_str())
        .or(task.created_by_session.as_deref())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

/// Whether Git could take `path` for a repository's `HEAD`, which is a link, a branch or a commit.
fn is_head(path: &Path) -> bool {
    if !path.symlink_metadata().is_ok_and(|at| !at.is_dir()) {
        return false;
    }
    let mut held = Vec::new();
    let read = ouro_sandbox::open_plain(path).and_then(|f| f.take(40).read_to_end(&mut held));
    let commit = held.len() == 40 && held.iter().all(u8::is_ascii_hexdigit);
    read.is_err() || held.starts_with(b"ref:") || commit
}

/// Whether `path`, an absolute one, is a repository's own: a `HEAD`, or in a `.git` or a folder with
/// Git's `HEAD`, but for a checkout kept in there.
fn is_repositorys(path: &Path) -> bool {
    let is = |path: &Path, name| is_named(path.file_name().unwrap_or_default(), name);
    if is(path, "HEAD") {
        return true;
    }
    for at in path.ancestors() {
        let at = at.canonicalize().unwrap_or_else(|_| at.into());
        if is(&at, ".git") || is_head(&at.join("HEAD")) {
            return true;
        }
        if at.join(".git").symlink_metadata().is_ok() {
            return false;
        }
    }
    false
}

/// The file `requested` names for `ctx`'s turn: anywhere on the machine for Family, whose turns act
/// as the owner. Everyone else stays inside the workspace, and writes nothing in the bundle's
/// [`OWNERS`], but for its [`Place::temp`], nor in an editor's session a repository's own files. A guest opens nothing
/// private but that and the files sent in its chat, and isn't told what is there. Nobody reaches the
/// running database. A leading `~/` is the home folder.
pub(crate) fn reach(
    place: &Place,
    requested: &str,
    ctx: &ToolContext,
    access: Access,
) -> Result<PathBuf, String> {
    let trust = ctx.trust;
    let root = &place.root;
    if trust < Trust::Family {
        place.root(trust)?;
    }
    let named = match (requested.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(requested),
    };
    let found = contain(root, &named.to_string_lossy());
    let at = match (&found, root.canonicalize()) {
        (Err(_), Ok(root)) => lexical(&root.join(&named)),
        _ => found.clone().unwrap_or_default(),
    };
    let own_temp = at.starts_with(place.temp(ctx));
    let found = match found {
        Err(_) if trust == Trust::Family => {
            Ok(root.canonicalize().map_or(named.clone(), |r| r.join(named)))
        }
        Err(e) if e.ends_with("outside the workspace") => Err(format!(
            "{e}, which is all a {trust:?}-trust turn can reach. Fix: use a path inside the workspace; the owner's own chats (Family trust) reach any file.{}",
            if trust == Trust::Friend {
                format!(" Otherwise, {}.", ctx.private_fix())
            } else {
                String::new()
            }
        )),
        // Before the private check: Own trust would not be enough for a file that is both.
        Ok(path)
            if trust < Trust::Family
                && access == Access::Write
                && !own_temp
                && place.is_fixed(ctx, &path) =>
        {
            let needed = if place.is_owners(&path) {
                Trust::Family
            } else {
                Trust::Own
            };
            let why = format!(
                "changing `{requested}` needs {}, and this turn has {trust:?} trust",
                needed.at_least()
            );
            Err(if place.is_psyche(&path) && !trust.is_guest() {
                format!(
                    "{why}: such a turn may have read a stranger's words, and these files instruct you in your owner's turns. They're still yours to change from a Family turn, such as your heartbeat. Fix: if this turn taught you something about yourself, note in your diary what happened and where it came from, and decide there."
                )
            } else {
                format!(
                    "{why}: it can decide trust, run as code or instruct the agent in the owner's turns. Fix: write in `{}`, use `schedule_task` for work that repeats, or have the owner ask in their own chat.",
                    place.temp(ctx).display()
                )
            })
        }
        _ if trust.is_guest()
            && place.is_private(ctx, &at)
            && !own_temp
            && (access == Access::Write || !is_sent_here(place, ctx, &at)) =>
        {
            Err(format!(
                "`{requested}` is private, so opening it needs Own or Family trust; this turn has {trust:?} trust, which opens only {} and the files sent in this chat, by the path they came with, except one another agent sent on for somebody else. Fix: write in this chat's own folder, `{}`; the owner can open a folder to this chat with `open_folder`. Otherwise, {}.",
                listed(&place.open_to(&place.chat(ctx))),
                place.temp(ctx).display(),
                ctx.private_fix()
            ))
        }
        Ok(path)
            if trust < Trust::Family
                && access == Access::Write
                && place.is_editors()
                && is_repositorys(&path) =>
        {
            Err(format!(
                "`{requested}` can't be changed in a {trust:?}-trust turn: a repository's own files (all of `.git`, and any folder with Git's `HEAD` file) are read-only below Family trust, so an editor's session can't commit then. Fix: change the project's other files and leave the commit to the owner, who can also start the session with `ouro-v2 acp-serve --trust family`."
            ))
        }
        found => found,
    }?;
    not_live_db(&found).map_err(|e| e.to_string())?;
    Ok(found)
}

/// Whether `own` leads to `name`. Windows drops a name's last dots and spaces, and what follows a
/// colon.
fn is_named(own: &std::ffi::OsStr, name: &str) -> bool {
    let own = own.to_string_lossy();
    let own = own.split(':').next().unwrap_or_default();
    own.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(name)
}

/// Whether `name` is a repository's own folder, or the file that says where that is.
fn is_git(name: &std::ffi::OsStr) -> bool {
    is_named(name, ".git")
}

/// Every [`is_git`] in `dir`.
fn git_folders(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if is_git(&entry.file_name()) {
            out.push(entry.path());
        } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
            git_folders(&entry.path(), out);
        }
    }
}

/// "`a`, `b`".
pub fn listed(names: &[String]) -> String {
    let names: Vec<_> = names.iter().map(|n| format!("`{n}`")).collect();
    names.join(", ")
}

/// `tool`, which changes files, saying which files need more trust than the rest.
pub(crate) fn changes_files(tool: ToolDescriptor) -> ToolDescriptor {
    let owners = OWNERS.map(|name| format!("`{name}`")).join(", ");
    tool.needing_for(
        format!(
            "a file outside the workspace or in your bundle's {owners} (this chat's own folder aside)"
        ),
        Trust::Family,
    )
    .needing_for("any other private file or open folder in your bundle", Trust::Own)
    .needing_for("a repository's own files in an editor session", Trust::Family)
}

fn is_sent_here(place: &Place, ctx: &ToolContext, path: &Path) -> bool {
    let real = path.canonicalize();
    real.is_ok_and(|real| place.sent_here(ctx).contains(&real))
}

/// Resolves `requested` against `root` and proves the result stays inside it,
/// rejecting traversal, escaping symlinks, and dangling symlinks fail-closed.
///
/// An absolute `requested` may spell the root canonically or as it was configured, through a
/// symlinked parent (macOS's `/var` is `/private/var`); both name the same directory, and the
/// rest of the path is checked component by component either way.
pub fn contain(root: &Path, requested: &str) -> Result<PathBuf, String> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    if requested.contains('\0') {
        return Err("path contains NUL byte".into());
    }
    let canonical = root
        .canonicalize()
        .map_err(|e| format!("workspace root is unavailable: {e}"))?;
    let lexical_path = lexical(&canonical.join(requested));
    let configured = root.is_absolute().then(|| lexical(root));
    let rel = lexical_path
        .strip_prefix(&canonical)
        .ok()
        .or_else(|| {
            configured
                .as_deref()
                .and_then(|c| lexical_path.strip_prefix(c).ok())
        })
        .ok_or_else(|| format!("`{requested}` is outside the workspace"))?;
    let mut cur = canonical.clone();
    let mut components = rel.components();
    while let Some(comp) = components.next() {
        cur.push(comp.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let real = cur.canonicalize().map_err(|_| {
                    format!("`{requested}` traverses a dangling or unreadable symlink")
                })?;
                if !real.starts_with(&canonical) {
                    return Err(format!("`{requested}` is outside the workspace"));
                }
                cur = real;
            }
            Ok(_) => {}
            // Alike, so a refusal doesn't tell a guest which private files exist.
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => {
                for rest in components {
                    cur.push(rest.as_os_str());
                }
                break;
            }
            Err(e) => return Err(format!("cannot resolve `{requested}`: {e}")),
        }
    }
    if cur.starts_with(&canonical) {
        Ok(cur)
    } else {
        Err(format!("`{requested}` is outside the workspace"))
    }
}

/// Desk's question for a lesson an agent keeps to itself. Desk asks it in other hosts with a hook,
/// which the engine doesn't run; its text is `EVERY_AGENT` in Desk's `hooks/lib/durable-files.cjs`.
const EVERY_AGENT: &str = "If this is a lesson, does it apply to every agent? Then offer it to all of them: open a pull request, without private details, in the repository that owns the behaviour (desk for how agents work, ouroboros for the harness) and leave only a pointer here. Not sure yet? Keep it here with the date you'll decide. lesson-capture has the route.";

/// How to write a line that won't stay true, in the words `ouro-daemon`'s `heart/notes.rs` checks.
const FOR_A_WHILE: &str = "If a line is true only for a while, say until when: \"Drop this line once owner/repo#12 merges.\" or \"Drop this line after 2027-01-04.\", as a sentence of its own, deletes the line then, and \"until owner/repo#12 lands\" or \"until 2027-01-04\" comes back to your heartbeat to rewrite.";

/// `said`, what a tool answers after it wrote `written`, with [`EVERY_AGENT`] and [`FOR_A_WHILE`] after it when one of
/// them is an agent's `psyche/TACIT.md`. The diary is mostly status, so it is left out.
pub(crate) fn ask_if_every_agent<'a>(
    said: String,
    written: impl IntoIterator<Item = &'a Path>,
) -> String {
    if written.into_iter().any(|p| p.ends_with("psyche/TACIT.md")) {
        format!("{said}\n\n{EVERY_AGENT}\n\n{FOR_A_WHILE}")
    } else {
        said
    }
}

/// `*` and `?` stay inside one path segment; `**` crosses segments; `{a,b}` is either.
pub(crate) fn glob_regex(pattern: &str) -> Result<Regex, String> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                i += 1;
                if chars.get(i + 1) == Some(&'/') {
                    i += 1;
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '{' if chars[i + 1..].contains(&'}') => {
                depth += 1;
                out.push_str("(?:");
            }
            ',' if depth > 0 => out.push('|'),
            '}' if depth > 0 => {
                depth -= 1;
                out.push(')');
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    out.push('$');
    Regex::new(&out).map_err(|e| format!("bad glob: {e}"))
}

fn walk(dir: &Path, trust: Trust, skip: &[PathBuf], out: &mut Vec<PathBuf>) {
    for (path, is_dir) in plain::list(dir, trust).unwrap_or_default() {
        if skip.contains(&path) || path.file_name().is_some_and(is_git) {
            continue;
        }
        if !is_dir {
            out.push(path);
        } else {
            walk(&path, trust, skip, out);
        }
        if out.len() > MAX_WALK_FILES {
            return;
        }
    }
}

/// Regular files under `dir` in sorted order, skipping `.git`, the privacy-guarded folders of the
/// owner's home and what `place` hides from `ctx`'s turn, and whether the walk stopped at its file limit before seeing them all.
pub(crate) fn files_under(place: &Place, ctx: &ToolContext, dir: &Path) -> (Vec<PathBuf>, bool) {
    // The workspace itself can be inside the bundle. A chat's own folder was let through by `reach`.
    let temp = place.bundle().join("state/tmp");
    if ctx.trust.is_guest() && place.is_private(ctx, dir) && !dir.starts_with(temp) {
        return (Vec::new(), false);
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    let mut skip = home.map_or_else(Vec::new, |h| ouro_sandbox::protected_folders(Path::new(&h)));
    skip.extend(place.hidden(ctx));
    files_under_skipping(dir, ctx.trust, &skip)
}

/// [`files_under`] with the folders to leave out given. A workspace that is itself inside one
/// is still walked: only a folder met on the way down is skipped, so macOS never asks about
/// Desktop or the Music library because the workspace is the whole home.
fn files_under_skipping(dir: &Path, trust: Trust, skip: &[PathBuf]) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    walk(dir, trust, skip, &mut files);
    let capped = files.len() > MAX_WALK_FILES;
    files.truncate(MAX_WALK_FILES);
    (files, capped)
}

pub(crate) fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Says `requested` does not exist and names files with the same name elsewhere in the
/// workspace, the usual cause being a wrong directory.
pub(crate) fn not_found(place: &Place, ctx: &ToolContext, requested: &str) -> String {
    format!(
        "`{requested}` does not exist{}",
        same_name_hint(place, ctx, requested)
    )
}

/// The end of a "does not exist" sentence: the workspace files that have the requested file
/// name (`". Files with that name: `a/x.rs`."`), or that none does.
pub(crate) fn same_name_hint(place: &Place, ctx: &ToolContext, requested: &str) -> String {
    let name = Path::new(requested.trim())
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    let (Some(name), Ok(canonical)) = (name, place.root(ctx.trust)) else {
        return ".".into();
    };
    let (files, _) = files_under(place, ctx, &canonical);
    let same: Vec<String> = files
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy() == name))
        .map(|p| format!("`{}`", rel(&canonical, p)))
        .collect();
    if same.is_empty() {
        return format!(
            "; no file in the workspace is named `{name}` (glob finds files by pattern)."
        );
    }
    let more = same.len().saturating_sub(SAME_NAME_SUGGESTIONS);
    let listed = same
        .into_iter()
        .take(SAME_NAME_SUGGESTIONS)
        .collect::<Vec<_>>()
        .join(", ");
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!(". Files with that name: {listed}{more}.")
}

/// The file's text for an edit, or why it cannot be edited.
fn text_of(
    place: &Place,
    ctx: &ToolContext,
    requested: &str,
    path: &Path,
) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => not_found(place, ctx, requested),
        _ => e.to_string(),
    })?;
    if meta.is_dir() {
        return Err(format!("`{requested}` is a directory, not a file"));
    }
    let bytes = plain::read(path, ctx.trust).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|_| "file is not UTF-8 text".to_string())
}

pub(crate) fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{key}` (string) is required"))
}

/// An optional whole-number argument. A number sent as a string, such as `"12"`, counts;
/// anything else that is not a whole number is an error rather than silently ignored.
pub(crate) fn int_arg(input: &Value, key: &str) -> Result<Option<i64>, String> {
    let bad = |shown: &dyn std::fmt::Display| format!("`{key}` is a whole number, not {shown}");
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15)
                    .map(|f| f as i64)
            })
            .map(Some)
            .ok_or_else(|| bad(n)),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| bad(&format!("`{s}`"))),
        Some(other) => Err(bad(other)),
    }
}

/// An optional whole-number argument that cannot be negative.
pub(crate) fn uint_arg(input: &Value, key: &str) -> Result<Option<usize>, String> {
    match int_arg(input, key)? {
        Some(n) if n < 0 => Err(format!("`{key}` is 0 or more, not {n}")),
        Some(n) => Ok(Some(n as usize)),
        None => Ok(None),
    }
}

/// An optional flag, `false` when absent. `"true"` and `"false"` as strings count.
pub(crate) fn bool_arg(input: &Value, key: &str) -> Result<bool, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s.trim() == "true" => Ok(true),
        Some(Value::String(s)) if s.trim() == "false" => Ok(false),
        Some(other) => Err(format!("`{key}` is true or false, not {other}")),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The 1-based, inclusive range of lines a `read_file` call asks for, from `start_line` and
/// `end_line` (negative counts back from the last line) or the older `offset` and `limit`.
fn read_range(a: &Value, total: usize) -> Result<(usize, usize), String> {
    let total_i = total as i64;
    let from_end = |n: i64| if n < 0 { total_i + n + 1 } else { n };
    // Lines count from 1, so a 0 is a field some models fill and don't use.
    let asked = |key| Ok::<_, String>(int_arg(a, key)?.filter(|n| *n != 0));
    let start_arg = match asked("start_line")? {
        Some(n) => Some(n),
        None => asked("offset")?,
    };
    let start = start_arg.map_or(1, from_end).max(1);
    let end = match asked("end_line")? {
        Some(raw) => {
            let end = from_end(raw);
            if end < start {
                return Err(format!(
                    "`end_line` {raw} comes before the first line asked for ({start}); the file has {}",
                    plural(total, "line", "lines")
                ));
            }
            end
        }
        None => {
            let limit = asked("limit")?.unwrap_or(DEFAULT_READ_LINES);
            if limit < 1 {
                return Err(format!("`limit` is 1 or more, not {limit}"));
            }
            start.saturating_add(limit - 1)
        }
    };
    Ok((start as usize, end.min(total_i).max(0) as usize))
}

impl FsTools {
    pub fn new(place: impl Into<Place>) -> Self {
        Self {
            place: place.into(),
        }
    }

    fn read_file(&self, a: &Value, ctx: &ToolContext) -> Result<String, String> {
        let requested = str_arg(a, "path")?;
        let path = reach(&self.place, requested, ctx, Access::Read)?;
        let meta = std::fs::metadata(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => not_found(&self.place, ctx, requested),
            _ => e.to_string(),
        })?;
        if meta.is_dir() {
            return Err(format!(
                "`{requested}` is a directory; list what is in it with glob (pattern `{}/*`)",
                requested.trim_end_matches('/')
            ));
        }
        if meta.len() > MAX_SCAN_BYTES {
            return Err(format!(
                "`{requested}` is {} MiB; read_file pages files up to {} MiB, so use shell (for example `sed -n '100,200p'` or `tail -n 200`) for this one",
                meta.len() >> 20,
                MAX_SCAN_BYTES >> 20
            ));
        }
        let mut reader = text::open(&path, ctx.trust).map_err(|e| e.to_string())?;
        if text::looks_binary(&mut reader).map_err(|e| e.to_string())? {
            return Err(format!(
                "`{requested}` is a binary file (it contains NUL bytes); read_file shows text, and view_image shows images"
            ));
        }
        let total = text::count_lines(&path, ctx.trust).map_err(|e| e.to_string())?;
        if total == 0 {
            return Ok("[the file is empty: 0 lines]".into());
        }
        let (start, end) = read_range(a, total)?;
        if start > total {
            return Ok(format!(
                "[no lines shown: line {start} is past the last line, {total}]"
            ));
        }

        let mut lines = text::Lines::new(reader);
        lines.skip(start - 1).map_err(|e| e.to_string())?;
        let mut shown: Vec<String> = Vec::new();
        let (mut bytes, mut cut, mut last, mut full) = (0usize, 0usize, start - 1, false);
        // Only a range the call gives the end of may be longer: most reads want a look.
        let asked = int_arg(a, "end_line")?.is_some_and(|n| n != 0)
            || int_arg(a, "limit")?.is_some_and(|n| n != 0);
        let room = ctx.room_bytes.filter(|_| asked);
        let most = room.unwrap_or(0).max(MAX_READ_OUTPUT_BYTES);
        // Where the usual page ends, if the range goes past it: entries, last line, cut lines, bad bytes.
        let mut page = None;
        let mut lossy = false;
        while last < end {
            let Some(line) = lines.next_line().map_err(|e| e.to_string())? else {
                break;
            };
            let (body, was_cut) = text::clip(&line.text, line.cut);
            let entry = format!("{:>6}\t{body}", line.number);
            let grown = bytes + entry.len() + 1;
            if !shown.is_empty() && grown > MAX_READ_OUTPUT_BYTES && page.is_none() {
                page = Some((shown.len(), last, cut, lossy));
            }
            if !shown.is_empty() && grown > most {
                full = true;
                break;
            }
            bytes += entry.len() + 1;
            cut += usize::from(was_cut);
            last = line.number;
            lossy = lines.lossy;
            shown.push(entry);
        }
        if shown.is_empty() {
            return Ok(format!(
                "[no lines shown: line {start} is past the last line, {total}]"
            ));
        }
        let fits_to = last;
        if full && let Some((entries, end, cut_by_then, lossy_by_then)) = page {
            // told: the footer names the shown range, why it stopped and the next start_line.
            shown.truncate(entries);
            (last, cut, lossy) = (end, cut_by_then, lossy_by_then);
        }
        let mut footer = format!("[lines {start}-{last} of {total}");
        if full {
            footer.push_str(&format!(
                "; stopped at the {} KiB output limit",
                MAX_READ_OUTPUT_BYTES / 1024
            ));
            if let Some(room) = room {
                footer.push_str(&format!(
                    "; lines {start}-{end} don't fit this chat, which has room for about {} KiB",
                    room / 1024
                ));
                if fits_to > last {
                    footer.push_str(&format!(", up to end_line {fits_to}"));
                }
            }
        }
        if last < total {
            footer.push_str(&format!("; continue with start_line {}", last + 1));
        }
        if cut > 0 {
            footer.push_str(&format!(
                "; {} cut to {} characters",
                plural(cut, "long line", "long lines"),
                text::MAX_LINE_CHARS
            ));
        }
        if lossy {
            footer.push_str("; bytes that are not UTF-8 show as \u{fffd}");
        }
        footer.push(']');
        Ok(format!("{}\n{footer}", shown.join("\n")))
    }

    /// `write_file`, or `append_file` when `append`. They are two tools because a model that had to
    /// add a flag after a long `content` often left it out, and lost the file.
    fn write_file(&self, a: &Value, ctx: &ToolContext, append: bool) -> Result<String, String> {
        let path = reach(&self.place, str_arg(a, "path")?, ctx, Access::Write)?;
        let content = str_arg(a, "content")?;
        let made = self.place.make(&path, ctx.trust);
        made.map_err(|e| e.to_string())?;
        let had = std::fs::metadata(&path).map_or(0, |m| m.len());
        let content = if self.place.is_habit(&path) && (!append || content.contains("---")) {
            // Lossy, so a file that isn't UTF-8 can still be replaced with one that is.
            let previous = match plain::read(&path, ctx.trust) {
                Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("cannot read the original habit: {e}")),
            };
            let origin = self.place.habit_origin.as_ref();
            if append && let Some(mut prefix) = previous {
                // A later part may close the header. Only change the bytes being appended.
                if !prefix.is_empty() && !prefix.ends_with('\n') && !content.starts_with('\n') {
                    prefix.push('\n');
                }
                let combined = format!("{prefix}{content}");
                match ouro_arc::with_habit_origin(&combined, Some(&prefix), origin) {
                    Cow::Borrowed(_) => Cow::Borrowed(content),
                    Cow::Owned(text) => Cow::Owned(
                        text.strip_prefix(&prefix)
                            .ok_or_else(|| {
                                "write the full habit with write_file, leaving out habit_origin"
                                    .to_string()
                            })?
                            .to_string(),
                    ),
                }
            } else if previous
                .as_deref()
                .is_some_and(|p| ouro_arc::cuts_habit_header(p, content))
            {
                return Err("this would replace a habit with an unfinished header; send everything up to the closing `---` in this first part".into());
            } else {
                ouro_arc::with_habit_origin(content, previous.as_deref(), origin)
            }
        } else {
            Cow::Borrowed(content)
        };
        let adjusted = matches!(content, Cow::Owned(_));
        let (bytes, shown) = (content.len(), rel(&self.place.root(ctx.trust)?, &path));
        let mut said = if append {
            let file = plain::open(&path, ctx.trust, How::Append);
            let mut last = *b"\n";
            file.and_then(|mut f| {
                if f.metadata()?.len() > 0 {
                    f.seek(SeekFrom::End(-1))?;
                    f.read_exact(&mut last)?;
                }
                if &last != b"\n" && !content.starts_with('\n') {
                    f.write_all(b"\n")?;
                }
                f.write_all(content.as_bytes())
            })
            .map_err(|e| e.to_string())?;
            format!(
                "added {bytes} bytes on a new line at the end of {shown}, after the {had} it had"
            )
        } else {
            plain::replace(&path, ctx.trust, content.as_bytes()).map_err(|e| e.to_string())?;
            match had {
                0 => format!("wrote {bytes} bytes to {shown}"),
                _ if adjusted => format!("replaced {had} bytes with {bytes} bytes in {shown}"),
                had => format!(
                    "overwritten: the {had} bytes this file had are gone, and it now holds only the {bytes} you just sent. If you meant to add to it, write the lost part again, then send each next part with append_file. ({shown})"
                ),
            }
        };
        if adjusted {
            said.push_str("; the harness manages habit_origin in the frontmatter");
        }
        Ok(ask_if_every_agent(said, [path.as_path()]))
    }

    fn edit_file(&self, a: &Value, ctx: &ToolContext) -> Result<String, String> {
        let requested = str_arg(a, "path")?;
        let path = reach(&self.place, requested, ctx, Access::Write)?;
        let old = str_arg(a, "old")?;
        let new = str_arg(a, "new")?;
        let all = a
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if old.is_empty() {
            return Err("`old` must not be empty".into());
        }
        let text = text_of(&self.place, ctx, requested, &path)?;
        let display = rel(&self.place.root(ctx.trust)?, &path);

        // `read_file` shows lines without their `\r`, so a multi-line `old` copied from it
        // carries plain newlines; in a CRLF file the same text is there with `\r\n`.
        let (mut wanted, mut replacement, mut note) = (Cow::Borrowed(old), Cow::Borrowed(new), "");
        if !text.contains(old) && old.contains('\n') && text.contains("\r\n") {
            let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
            let old_crlf = crlf(old);
            if text.contains(&old_crlf) {
                wanted = Cow::Owned(old_crlf);
                replacement = Cow::Owned(crlf(new));
                note = " (matched with the file's CRLF line endings)";
            }
        }

        // Each match counts on from the one before, so many matches in a big file stay quick.
        let (mut line, mut from) = (1, 0);
        let starts: Vec<usize> = text
            .match_indices(wanted.as_ref())
            .map(|(i, _)| {
                line += diagnose::line_at(&text[from..], i - from) - 1;
                from = i;
                line
            })
            .collect();
        match (starts.len(), all) {
            (0, _) => Err(diagnose::edit_miss(&display, &text, old, new)),
            (n, false) if n > 1 => Err(format!(
                "`old` matches {n} places in {display}, at lines {}; add surrounding lines to make it unique, or set replace_all to change them all",
                diagnose::line_list(&starts)
            )),
            (count, _) => {
                let updated = if all {
                    text.replace(wanted.as_ref(), &replacement)
                } else {
                    text.replacen(wanted.as_ref(), &replacement, 1)
                };
                let updated = self.place.for_write(&path, updated, Some(&text))?;
                if updated == text && wanted != replacement {
                    return Err("the original habit attribution is kept; edit the habit's instructions or rhythm instead".into());
                }
                plain::replace(&path, ctx.trust, updated.as_bytes()).map_err(|e| e.to_string())?;
                // Where each replacement now starts: earlier ones shift the later ones.
                let shift =
                    replacement.matches('\n').count() as i64 - wanted.matches('\n').count() as i64;
                let landed: Vec<usize> = starts
                    .iter()
                    .enumerate()
                    .map(|(k, &line)| (line as i64 + k as i64 * shift).max(1) as usize)
                    .collect();
                let at = if count == 1 {
                    format!("line {}", landed[0])
                } else {
                    format!("lines {}", diagnose::line_list(&landed))
                };
                let said = format!("replaced {count} occurrence(s) in {display} at {at}{note}");
                Ok(ask_if_every_agent(said, [path.as_path()]))
            }
        }
    }

    fn glob(&self, a: &Value, ctx: &ToolContext) -> Result<String, String> {
        let re = glob_regex(str_arg(a, "pattern")?)?;
        let root = self.place.root(ctx.trust)?;
        let found: Vec<String> = files_under(&self.place, ctx, &root)
            .0
            .iter()
            .map(|p| rel(&root, p))
            .filter(|r| re.is_match(r))
            .take(MAX_RESULTS + 1)
            .collect();
        Ok(render_list(found))
    }
}

fn render_list(mut items: Vec<String>) -> String {
    let truncated = items.len() > MAX_RESULTS;
    items.truncate(MAX_RESULTS);
    if items.is_empty() {
        return "no matches".into();
    }
    let mut out = items.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n[truncated at {MAX_RESULTS} results; narrow the search]"
        ));
    }
    out
}

fn schema(required: &[&str], props: Value) -> Value {
    json!({"type": "object", "required": required, "properties": props})
}

impl ToolExecutor for FsTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let context_side = |side: &str| {
            json!({
                "type": "integer",
                "minimum": 0,
                "maximum": grep::MAX_CONTEXT,
                "description": format!("Lines to show {side} each match in content mode; overrides context_lines on that side, unless both sides are 0.")
            })
        };
        vec![
            ToolDescriptor::new(
                "read_file",
                "Read a text file as numbered lines: the first 2000 lines or 64 KiB by default. With end_line or limit, returns the requested range if the chat has room, or says how much fits; end_line -1 asks for the whole file. With Friend trust or lower, the agent's own folder opens only `skills`, folders the owner opened to this chat and files sent here.",
                schema(
                    &["path"],
                    json!({
                        "path": {"type": "string", "description": "Workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."},
                        "start_line": {"type": "integer", "description": "First line, from 1; negative counts back from the last (-1)."},
                        "end_line": {"type": "integer", "description": "Last line, inclusive; negative counts back too. Instead of limit."},
                        "limit": {"type": "integer", "minimum": 1, "description": "Most lines."}
                    }),
                ),
            )
            .with_outside("a file"),
            changes_files(ToolDescriptor::new(
                "write_file",
                "Create or overwrite a UTF-8 text file, creating parent directories. Returns the bytes written and replaced. To add to a file, use append_file. For a new habit, write habits/<id>.md under your agent bundle with --- frontmatter; the harness records who asked, not you.",
                schema(
                    &["path", "content"],
                    json!({
                        "path": {"type": "string", "description": "Destination file: workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."},
                        "content": {"type": "string", "description": "Complete UTF-8 text to write to the file."}
                    }),
                ),
            )
            .with_effect(Effect::Write, false)),
            changes_files(ToolDescriptor::new(
                "append_file",
                "Add UTF-8 text to the end of a file, on a new line, creating it if missing. For a file too long for one call: write_file its start, then append_file each next part. Returns the bytes added.",
                schema(
                    &["path", "content"],
                    json!({
                        "path": {"type": "string", "description": "The file to add to: workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."},
                        "content": {"type": "string", "description": "The next part of the file."}
                    }),
                ),
            )
            .with_effect(Effect::Write, false)),
            changes_files(ToolDescriptor::new(
                "edit_file",
                "Replace exact text in a file. It fails when `old` is missing, or matches more than once without replace_all; a miss shows the closest lines and what differs. Returns the count and the line each replacement starts on.",
                schema(
                    &["path", "old", "new"],
                    json!({
                        "path": {"type": "string", "description": "The existing UTF-8 file to edit: workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."},
                        "old": {"type": "string", "description": "Exact non-empty literal text to find and replace."},
                        "new": {"type": "string", "description": "Replacement text to substitute for old."},
                        "replace_all": {"type": "boolean", "description": "Set true to replace every occurrence instead of requiring a single unique match (default false)."}
                    }),
                ),
            )
            .with_effect(Effect::Write, false)),
            ToolDescriptor::new(
                "glob",
                "List workspace files matching a glob (`*` and `?` within one segment, `**` across directories, `{a,b}` either one), sorted, skipping `.git`, at most 500.",
                schema(
                    &["pattern"],
                    json!({
                        "pattern": {"type": "string", "description": "Glob pattern relative to the workspace root (for example `src/**/*.rs` or `**/*.{ts,tsx}`)."}
                    }),
                ),
            )
            .with_outside("file names"),
            ToolDescriptor::new(
                "grep",
                "Search text files with a Rust regex. Optional path, glob (without `/` it matches file names at any depth), case_insensitive, output_mode (`content`, `files_with_matches` or `count`) and context lines. Returns up to 500 matches or 64 KiB; binary files are skipped.",
                schema(
                    &["pattern"],
                    json!({
                        "pattern": {"type": "string", "description": "Rust regular expression matched against each line; escape ( ) [ ] { } . * + ? | ^ $ to match them literally."},
                        "path": {"type": "string", "description": "Optional file or directory to search instead of the whole workspace: workspace-relative, `~/...` or absolute. Outside the workspace needs Family trust."},
                        "glob": {"type": "string", "description": "Optional glob over candidate files: without a `/` it matches file names at any depth (`*.rs`, `*.{ts,tsx}`), with one it matches workspace-relative paths (`src/**/*.rs`)."},
                        "case_insensitive": {"type": "boolean", "description": "Set true to ignore letter case (default false)."},
                        "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "description": "`content` (default) prints matching lines as `file:line:text`; `files_with_matches` prints each matching file once; `count` prints `file:count` per file and a total."},
                        "context_lines": {"type": "integer", "minimum": 0, "maximum": grep::MAX_CONTEXT, "description": "Lines to show before and after each match in content mode (default 0)."},
                        "before_lines": context_side("before"),
                        "after_lines": context_side("after")
                    }),
                ),
            )
            .with_outside("files"),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "read_file" => self.read_file(&call.input, ctx),
            "write_file" => self.write_file(&call.input, ctx, false),
            "append_file" => self.write_file(&call.input, ctx, true),
            "edit_file" => self.edit_file(&call.input, ctx),
            "glob" => self.glob(&call.input, ctx),
            "grep" => grep::grep(&self.place, &call.input, ctx),
            other => Err(format!("unknown tool `{other}`")),
        };
        match result {
            Ok(text) if call.name == "read_file" => {
                let path = call.input["path"].as_str().unwrap_or_default();
                ToolOutcome::ok(text).with_words(Words::From(format!("file {path}")))
            }
            Ok(text) => ToolOutcome::ok(text),
            Err(e) => ToolOutcome::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_leave_out_the_privacy_guarded_folders_of_home() {
        let home = tempfile::tempdir().unwrap();
        let home = ouro_sandbox::canonical(home.path()).unwrap();
        for file in [
            "notes.txt",
            "Desktop/a.txt",
            "Music/Music/b.txt",
            "code/c.txt",
        ] {
            let path = home.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
        }
        let skip = ouro_sandbox::protected_folders(&home);
        let names =
            |files: Vec<PathBuf>| -> Vec<String> { files.iter().map(|p| rel(&home, p)).collect() };
        let (files, capped) = files_under_skipping(&home, Trust::Own, &skip);
        assert!(!capped);
        assert_eq!(names(files), vec!["code/c.txt", "notes.txt"]);
        // A workspace inside a guarded folder is the owner's choice and is walked.
        let (files, _) = files_under_skipping(&home.join("Desktop"), Trust::Own, &skip);
        assert_eq!(names(files), vec!["Desktop/a.txt"]);
    }

    #[test]
    fn a_guest_opens_only_the_private_files_sent_in_its_own_chat() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("state/ouro.db")).unwrap();
        let send = |chat: &str, thread: Option<&str>, name: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, name).unwrap();
            let payload = json!({"params": {"transport": "mail", "conversation_id": chat,
                "thread_id": thread, "attachments": [{"path": path}]}});
            let event = ouro_arc::InboundEvent {
                transport: "mail",
                idempotency_key: name,
                payload: &payload,
            };
            store.record_inbound(&event, 1).unwrap();
        };
        send("sam", None, "state/s/plan.pdf");
        send("robin", None, "state/r/plan.pdf");
        send("sam", Some("7"), "state/t/plan.pdf");
        // A file outside `state` isn't one that was sent, whatever a record says.
        send("sam", None, "desk/plan.pdf");
        let place = Place {
            store: Some(Arc::new(store)),
            ..Place::from(dir.path())
        };
        let ctx = |session: &str, subagent_depth: u32| ToolContext {
            bundle_id: "b".into(),
            session_id: session.into(),
            trust: Trust::Friend,
            approved: false,
            subagent_depth,
            action_key: None,
            room_bytes: None,
        };
        let opens = |session: &str, subagent_depth: u32| -> Vec<String> {
            let ctx = ctx(session, subagent_depth);
            let files = ["state/s", "state/r", "state/t", "desk"];
            let named = files.map(|f| format!("{f}/plan.pdf"));
            let opened = named
                .into_iter()
                .filter(|f| reach(&place, f, &ctx, Access::Read).is_ok());
            opened.collect()
        };
        assert_eq!(opens("mail:sam", 0), ["state/s/plan.pdf"]);
        assert_eq!(opens("mail:robin", 0), ["state/r/plan.pdf"]);
        assert_eq!(opens("mail:sam#7", 0), ["state/t/plan.pdf"]);
        assert_eq!(opens("mail:sam/sub-1/sub-2", 2), ["state/s/plan.pdf"]);
        assert_eq!(opens("mail:sam#side", 0), ["state/s/plan.pdf"]);
        // A chat that only looks like a child of another opens nothing.
        assert!(opens("mail:sam/sub-1", 0).is_empty());
        // A reminder opens what the chat that asked for it does.
        let task = json!({"id": "t1", "title": "t", "prompt": "p", "schedule": "1h",
            "enabled": true, "one_shot": true, "status": "active", "created_by_session": "mail:sam"});
        let store = place.store.as_ref().unwrap();
        let task = serde_json::from_value(task).unwrap();
        store.create_scheduled_task(&task).unwrap();
        assert_eq!(opens("scheduled:t1", 0), ["state/s/plan.pdf"]);
        // So does a watch that one of a guest's jobs set, and the owner's stays in its own session.
        for (id, trust, chat) in [
            ("w1", "friend", "mail:sam"),
            ("w2", "family", "scheduled:t1"),
        ] {
            let watch = json!({"id": id, "title": "t", "prompt": "p", "schedule": "1h",
                "enabled": true, "one_shot": true, "status": "active", "trust": trust,
                "created_by_session": "scheduled:t1",
                "made_for": {"asked": {}, "whose": "sam", "chat": "mail:sam"}});
            let watch = serde_json::from_value(watch).unwrap();
            assert_eq!(made_in(&watch), Some(chat));
            store.create_scheduled_task(&watch).unwrap();
        }
        assert_eq!(opens("scheduled:w1", 0), ["state/s/plan.pdf"]);

        // Temporary files stay in the chat they were made in, and the agent's own are private.
        let (sam, robin) = (ctx("mail:sam", 0), ctx("mail:robin", 0));
        let draft = place.temp(&sam).join("draft.txt");
        for path in [&draft, &dir.path().join("state/tmp/own.txt")] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        let draft = draft.to_string_lossy();
        assert!(reach(&place, &draft, &sam, Access::Write).is_ok());
        assert!(reach(&place, &draft, &robin, Access::Read).is_err());
        assert!(reach(&place, "state/tmp/own.txt", &sam, Access::Read).is_err());

        // The refusal is the same whether or not the file exists.
        let refusal = |path: &str| {
            let said = reach(&place, path, &sam, Access::Read).unwrap_err();
            said.replace(path, "it")
        };
        for path in ["state/r/plan.pdf/x", "desk/../state/r/plan.pdf/x"] {
            assert_eq!(refusal(path), refusal("state/r/none"), "{path}");
        }
    }

    /// Another agent asks for several people in one chat.
    #[test]
    fn a_guest_opens_only_the_files_sent_on_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("state/ouro.db")).unwrap();
        let kit = json!({"trust": "friend", "who": "k1"});
        let nora = json!({"trust": "friend", "name": "Nora", "chat": "imessage"});
        let sent = [
            ("kit", kit.clone()),
            ("zoe", json!({"who": "z1"})),
            ("nora", nora),
            ("both", kit),
            ("both", json!({"who": "z1"})),
            // From before agents said whose ask they pass on, or said who that is.
            ("old", Value::Null),
            ("unsaid", json!({"trust": "friend"})),
        ];
        for (n, (name, asked)) in sent.iter().enumerate() {
            let path = dir.path().join("state").join(name);
            std::fs::write(&path, name).unwrap();
            let payload = json!({"params": {"transport": "a2a", "conversation_id": "biscuit",
                "attachments": [{"path": path}], "transport_meta": {"asked_by": asked}}});
            let event = ouro_arc::InboundEvent {
                transport: "a2a",
                idempotency_key: &n.to_string(),
                payload: &payload,
            };
            store.record_inbound(&event, 1).unwrap();
        }
        let place = Place {
            store: Some(Arc::new(store)),
            ..Place::from(dir.path())
        };
        let ctx = ToolContext {
            bundle_id: "b".into(),
            session_id: "a2a:biscuit".into(),
            trust: Trust::Friend,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        };
        let opens = |agent: Option<&str>, whose: Value| -> Vec<&'static str> {
            let by = json!({"asked": {}, "agent": agent, "whose": whose.to_string(),
                "chat": "a2a:biscuit"});
            let by: MadeFor = serde_json::from_value(by).unwrap();
            let place = place.clone();
            let place = place.with_runs_for(Arc::new(move |_| Some(by.clone())));
            let names = ["kit", "zoe", "nora", "both", "old", "unsaid"].into_iter();
            let opened = names.filter(|name| {
                let path = format!("state/{name}");
                let opens = reach(&place, &path, &ctx, Access::Read).is_ok();
                let real = dir.path().join(path).canonicalize().unwrap();
                // A command reads what the file tools open.
                assert_eq!(place.readable(&ctx).0.contains(&real), opens, "{name}");
                opens
            });
            opened.collect()
        };
        let agent = Some("biscuit");
        for (whose, own) in [
            (json!(["friend", "k1"]), vec!["kit", "both"]),
            (json!(["friend", "z1"]), vec!["zoe", "both"]),
            (json!(["friend", "Nora", "imessage"]), vec!["nora"]),
            // Trusted less than when it was sent, he is still himself.
            (json!(["acquaintance", "k1"]), vec!["kit", "both"]),
            (json!(["friend", "k2"]), vec![]),
        ] {
            let all = [own, vec!["old", "unsaid"]].concat();
            assert_eq!(opens(agent, whose), all);
        }
        // In its own name, the agent opens all it sent.
        let all = ["kit", "zoe", "nora", "both", "old", "unsaid"];
        assert_eq!(opens(None, json!("friend-biscuit")), all);
        // Work that doesn't say whose it is may be anybody's.
        let old = |path: &str| reach(&place, path, &ctx, Access::Read).is_ok();
        assert!(old("state/old") && !old("state/kit"));
        // Unless the agent began it in its own name, and has no friend record to know it by.
        let own = place.clone().with_in_own_name(Arc::new(|_| true));
        for name in all {
            let path = format!("state/{name}");
            assert!(reach(&own, &path, &ctx, Access::Read).is_ok(), "{name}");
        }
    }

    #[test]
    fn globs_take_brace_alternatives() {
        let re = glob_regex("**/*.{ts,tsx}").unwrap();
        assert!(re.is_match("a/b.ts") && re.is_match("c.tsx") && !re.is_match("d.js"));
        let literal = glob_regex("weird{name").unwrap();
        assert!(literal.is_match("weird{name"));
    }

    #[test]
    fn numbers_sent_as_strings_count_and_junk_is_refused() {
        let input = json!({"a": "12", "b": 3, "c": -4, "d": "x", "e": 2.0, "f": true});
        assert_eq!(int_arg(&input, "a").unwrap(), Some(12));
        assert_eq!(int_arg(&input, "b").unwrap(), Some(3));
        assert_eq!(int_arg(&input, "e").unwrap(), Some(2));
        assert_eq!(int_arg(&input, "missing").unwrap(), None);
        assert!(int_arg(&input, "d").unwrap_err().contains("whole number"));
        assert!(int_arg(&input, "f").is_err());
        assert!(uint_arg(&input, "c").is_err());
        assert!(bool_arg(&input, "f").unwrap());
        assert!(bool_arg(&json!({"f": "yes"}), "f").is_err());
    }

    #[test]
    fn read_ranges_resolve_from_either_end() {
        let range = |input: Value| read_range(&input, 10);
        assert_eq!(range(json!({})).unwrap(), (1, 10));
        assert_eq!(
            range(json!({"start_line": 3, "end_line": 5})).unwrap(),
            (3, 5)
        );
        assert_eq!(range(json!({"offset": 4, "limit": 2})).unwrap(), (4, 5));
        assert_eq!(range(json!({"start_line": -3})).unwrap(), (8, 10));
        assert_eq!(range(json!({"start_line": -30})).unwrap(), (1, 10));
        assert_eq!(
            range(json!({"start_line": 2, "end_line": -2})).unwrap(),
            (2, 9)
        );
        assert_eq!(range(json!({"start_line": 0})).unwrap(), (1, 10));
        assert!(range(json!({"start_line": 5, "end_line": 4})).is_err());
        assert_eq!(
            range(json!({"start_line": 0, "end_line": 0, "offset": 4, "limit": 2})).unwrap(),
            (4, 5)
        );
        assert_eq!(range(json!({"offset": 0, "limit": 0})).unwrap(), (1, 10));
        assert!(range(json!({"limit": -1})).is_err());
        assert_eq!(range(json!({"start_line": 20})).unwrap().0, 20);
    }
}
