//! Lower-layer execution callbacks. Layers above implement these; layers below consume them,
//! so no crate imports upward.

use crate::message::{
    ContentBlock, ESTIMATED_MEDIA_BYTES, Effect, Message, SILENT_REPLY, ToolDescriptor,
    estimate_block_bytes,
};
use crate::outside::Words;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

mod calls;
pub use calls::{CallReport, ModelCall, ModelCallLog, Recording};

/// The longest one foreground shell command may run. A turn may make no progress for that long and
/// still be working, so `scheduler.detachedTurnIdleMinutes` starts above it.
pub const MAX_SHELL_TIMEOUT_MS: u64 = 600_000;

/// `PATH`, then the folders this computer's tools go in, which the `PATH` of an ssh or launchd run
/// can lack. A helper started with it is found the same way whoever started `ouro-v2`.
pub fn tool_path() -> std::ffi::OsString {
    with_tool_folders(std::env::var_os("PATH").unwrap_or_default())
}

fn with_tool_folders(path: std::ffi::OsString) -> std::ffi::OsString {
    if cfg!(windows) {
        return path;
    }
    let mut dirs: Vec<_> = std::env::split_paths(&path).collect();
    dirs.extend(std::env::home_dir().map(|home| home.join(".local/bin")));
    dirs.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/opt/node@22/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(Into::into),
    );
    dirs.extend(std::env::home_dir().and_then(|home| nvm_bin(&home)));
    if let Some(tools) = crate::tools::folder() {
        dirs.extend([tools.join("node/bin"), tools]);
    }
    std::env::join_paths(dirs).unwrap_or(path)
}

/// Has `cmd` name its program by path when it has a `PATH` of its own to find it on. Asked for by
/// name, such a program is started by a fork that tells of its exec through a pipe, and `spawn`
/// reads that pipe to its end. On macOS a child another thread starts at that moment can take the
/// pipe along, and then `spawn` waits until that child exits, past any deadline. Call it before
/// anything but the arguments, variables and folder is set: only those are kept.
pub fn find_program(cmd: &mut std::process::Command) {
    let program = std::path::Path::new(cmd.get_program());
    let mut set = cmd.get_envs();
    let path = set.find_map(|(name, value)| value.filter(|_| name == "PATH"));
    let (Some(path), true) = (path, cfg!(unix) && program.components().count() == 1) else {
        return;
    };
    let mut places = std::env::split_paths(path).map(|dir| dir.join(program));
    let Some(found) = places.find(|p| p.is_absolute() && runs(p)) else {
        return;
    };
    let mut by_path = std::process::Command::new(found);
    by_path.args(cmd.get_args());
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => by_path.env(name, value),
            None => by_path.env_remove(name),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        by_path.current_dir(dir);
    }
    *cmd = by_path;
}

/// [`std::process::Command::output`] for a program that may run beside others.
pub trait OutputOnceEnded {
    /// The program's exit status and all it wrote. It reads until the program ends, not until its
    /// output closes: macOS can't make a pipe or socket that new processes never inherit, so an
    /// unrelated process started at that moment can hold it open for as long as it lives. What
    /// something the program left running writes later is not read. Standard input is empty.
    fn output_once_ended(&mut self) -> std::io::Result<std::process::Output>;

    /// Like [`Self::output_once_ended`], but a program still running after `limit` is ended, and
    /// the error is `TimedOut`. With no time left it isn't started.
    #[cfg(unix)]
    fn output_within(&mut self, limit: Duration) -> std::io::Result<std::process::Output>;

    /// Like [`Self::output_once_ended`], but streams stdout to `to` rather than keeping it in memory.
    /// The returned output has empty stdout.
    fn output_to_once_ended(
        &mut self,
        to: &mut dyn std::io::Write,
    ) -> std::io::Result<std::process::Output>;
}

#[cfg(unix)]
fn runs(program: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(program).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runs(program: &std::path::Path) -> bool {
    program.is_file()
}

/// The folder of the newest Node that nvm keeps and `ouro` can run on (22.12, package.json's
/// `engines`). Only an interactive shell puts it on `PATH`. One folder, so that `node` and `npm`
/// come from the same Node.
fn nvm_bin(home: &std::path::Path) -> Option<std::path::PathBuf> {
    let version = |name: &std::ffi::OsStr| -> Option<Vec<u32>> {
        let parts = name.to_str()?.strip_prefix('v')?.split('.');
        parts.map(|part| part.parse().ok()).collect()
    };
    std::fs::read_dir(home.join(".nvm/versions/node"))
        .ok()?
        .flatten()
        .filter_map(|v| Some((version(&v.file_name())?, v.path().join("bin"))))
        .filter(|(version, bin)| *version >= vec![22, 12] && bin.join("node").exists())
        .max()
        .map(|(_, bin)| bin)
}

#[cfg(test)]
mod tool_path_tests {
    /// A script that hid `lsof: command not found` took a busy folder for an idle one.
    #[cfg(unix)]
    #[test]
    fn the_systems_own_tools_are_found_on_a_short_path() {
        let path = super::with_tool_folders("/usr/bin:/bin".into());
        let dirs: Vec<_> = std::env::split_paths(&path).collect();
        for dir in ["/usr/sbin", "/sbin"] {
            assert!(dirs.contains(&dir.into()), "{dir} is not in {dirs:?}");
        }
    }

    /// The process the command leaves behind stands in for one macOS let inherit the output: both
    /// hold it open without being the command.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_finished_programs_output_waits_for_no_other_process() {
        use super::OutputOnceEnded;
        let began = std::time::Instant::now();
        let mut long = std::process::Command::new("/bin/sh");
        // More than a socket holds, so it is read while the program runs too.
        long.args([
            "-c",
            "sleep 30 & printf '%0300000d' 7; echo why >&2; exit 3",
        ]);
        let said = long.output_once_ended().unwrap();
        assert!(began.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(said.status.code(), Some(3));
        assert_eq!(said.stdout.len(), 300_000);
        assert!(said.stdout.ends_with(b"07"));
        assert_eq!(said.stderr, b"why\n");
        let missing = std::process::Command::new("/no/such/program").output_once_ended();
        assert!(missing.is_err());
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_program_looked_up_on_a_path_of_its_own_is_started_by_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ouro-find-{}", std::process::id()));
        let (first, second) = (dir.join("first"), dir.join("second"));
        for (place, mode) in [(&first, 0o644), (&second, 0o755)] {
            std::fs::create_dir_all(place).unwrap();
            let tool = place.join("ouro-tool");
            // Only the child opens the script for writing. Otherwise a parallel test's fork can
            // hold it open until its exec, and Linux refuses to run the script (ETXTBSY).
            let wrote = std::process::Command::new("/bin/sh")
                .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
                .arg("#!/bin/sh\necho \"$1 $KEPT ${GONE-gone} $PWD\"\n")
                .arg(&tool)
                .status()
                .unwrap();
            assert!(
                wrote.success(),
                "writing {} failed: {wrote}",
                tool.display()
            );
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let start = |program: &str| {
            let mut cmd = std::process::Command::new(program);
            let path = std::env::join_paths([&first, &second]).unwrap();
            cmd.arg("arg").env("PATH", path).env("KEPT", "kept");
            cmd.env_remove("GONE").current_dir("/");
            super::find_program(&mut cmd);
            cmd
        };
        let mut found = start("ouro-tool");
        assert_eq!(
            found.get_program(),
            second.join("ouro-tool"),
            "the one that can run"
        );
        let said = found.output().unwrap().stdout;
        assert_eq!(String::from_utf8(said).unwrap(), "arg kept gone /\n");
        for left in ["ouro-no-such-tool", "/bin/sh", "./ouro-tool"] {
            assert_eq!(start(left).get_program(), left);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn nvms_newest_node_that_runs_ouro_is_found() {
        let home = std::env::temp_dir().join(format!("ouro-nvm-{}", std::process::id()));
        let install = |version: &str| {
            let bin = home.join(".nvm/versions/node").join(version).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("node"), "").unwrap();
            bin
        };
        let mut found = vec![super::nvm_bin(&home)];
        for version in ["v9.11.2", "v22.5.0", "v22.12.0", "v24.9.0", "v24.10.0"] {
            install(version);
            found.push(super::nvm_bin(&home));
        }
        let bin = |version| Some(install(version));
        let expected = [
            None,
            None,
            None,
            bin("v22.12.0"),
            bin("v24.9.0"),
            bin("v24.10.0"),
        ];
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(found, expected);
    }
}

/// Whose words a piece of guidance is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Voice {
    /// Somebody writing in the chat.
    Person,
    /// Another of the agent's sessions, for the chat.
    News,
    Harness,
}

/// One piece of guidance for a running turn.
#[derive(Debug)]
struct Guidance {
    text: String,
    from: Voice,
    note_id: Option<String>,
    /// The pictures that go with the words.
    pictures: Vec<ContentBlock>,
    /// When the person the turn answers sent it. `None` when it is no message of theirs.
    sent_ms: Option<u64>,
    /// Whether it should change what the turn is about to do.
    urgent: bool,
    /// Whether no call that changes anything may run before the turn reads it.
    holds_changes: bool,
}

#[derive(Debug, Default)]
struct Steering {
    queued: Vec<Guidance>,
    read: Vec<String>,
    /// Whether the turn has read anything another session brought.
    read_news: bool,
    /// Whether the turn has read nothing that a person wrote for it to answer.
    unasked: bool,
    /// The request that a message lets go unless it has begun to answer.
    gives_way: Option<Beside>,
    /// The request under way in a chat's turn, which an answer that went out beside it lets go.
    under_way: Option<Beside>,
    /// Whether words that bear on what the turn resumes with can't be shown to it.
    misses_words: bool,
    /// Whether a provider refused a request of this turn, which went again without its pictures.
    pictures_refused: bool,
}

impl Steering {
    fn knows(&self, id: &str) -> bool {
        self.read.iter().any(|seen| seen == id)
            || self
                .queued
                .iter()
                .any(|piece| piece.note_id.as_deref() == Some(id))
    }

    fn let_go(&mut self) {
        if let Some(request) = self.gives_way.take() {
            request.mark(GAVE_WAY, FIRST_BEGAN);
        }
    }

    fn take(&mut self, count: usize) -> impl Iterator<Item = (String, Vec<ContentBlock>)> + '_ {
        self.read_news |= self.queued[..count].iter().any(|g| g.from == Voice::News);
        // Overheard words have no time sent: they get a turn of their own, which owes the answer.
        self.unasked &= !self.queued[..count].iter().any(|g| g.sent_ms.is_some());
        let read = &mut self.read;
        self.queued.drain(..count).filter_map(move |piece| {
            if let Some(id) = piece.note_id {
                if read.contains(&id) {
                    return None;
                }
                read.push(id);
            }
            Some((piece.text, piece.pictures))
        })
    }
}

struct ApprovalStop(Box<dyn Fn() -> Result<(), String> + Send + Sync>);

impl std::fmt::Debug for ApprovalStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApprovalStop")
    }
}

/// Whether the turn was told something it hasn't read ([`CancelToken::before_changes`]).
struct Unread(Box<dyn Fn() -> bool + Send + Sync>);

impl std::fmt::Debug for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unread")
    }
}

/// The message a turn answers, shared by the turn and its sub-agents.
#[derive(Debug)]
pub struct Answering {
    who: Answers,
    ending: Ending,
    /// The reports it read of sub-agents an earlier turn started, each as the session that read it
    /// and the sub-agent's.
    read: Mutex<Vec<(String, String)>>,
    /// Somebody else has asked for something in it since it began.
    joined: AtomicBool,
}

/// What an [`Answering`] is told apart by, saved with an approval for the turn that goes on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answers {
    key: String,
    /// The other messages it was asked to answer along with that one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    also: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    afresh: Option<String>,
    /// The chat it acts for, when that is elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat: Option<String>,
    /// When the turn read its chat, or for a job when the turn that handed it off did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    knows_ms: Option<u64>,
    /// The job it works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job: Option<String>,
    /// Who in a group wrote the message it answers first, empty when that isn't known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asker: Option<String>,
    /// Who wrote its messages, when that is several people.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    askers: Vec<String>,
    /// One of its messages stays unanswered, for another turn, unless this one replies.
    #[serde(default)]
    owes: bool,
}

impl Answering {
    /// `key` stays the same when the turn goes on after an approval or a restart.
    pub fn new(key: &str) -> Self {
        Self::going_on(Answers {
            key: key.into(),
            also: Vec::new(),
            afresh: None,
            chat: None,
            knows_ms: None,
            job: None,
            asker: None,
            askers: Vec::new(),
            owes: false,
        })
    }

    /// A turn that answers `key` without being told what the turn before it did. `id` is its own.
    pub fn afresh(key: &str, id: String) -> Self {
        Self::going_on(Answers {
            key: key.into(),
            also: Vec::new(),
            afresh: Some(id),
            chat: None,
            knows_ms: None,
            job: None,
            asker: None,
            askers: Vec::new(),
            owes: false,
        })
    }

    /// It was asked to answer the messages `keys` too.
    pub fn along_with(mut self, keys: &[String]) -> Self {
        self.who.also = keys.to_vec();
        self
    }

    /// It works on `job`, which `chat` handed off: the chat hears what it did only when it is told how
    /// the job ended.
    pub fn for_job(mut self, job: &str, chat: &str) -> Self {
        (self.who.job, self.who.chat) = (Some(job.into()), Some(chat.into()));
        self
    }

    /// It goes by what its chat held at `at_ms`.
    pub fn knowing(mut self, at_ms: u64) -> Self {
        self.who.knows_ms = Some(at_ms);
        self
    }

    /// Until when it knows what its chat was told; 0 when that isn't known.
    pub fn knows_ms(&self) -> u64 {
        self.who.knows_ms.unwrap_or_default()
    }

    /// The chat it acts for, when that is elsewhere.
    pub fn chat(&self) -> Option<&str> {
        self.who.chat.as_deref()
    }

    /// The job it works on.
    pub fn job(&self) -> Option<&str> {
        self.who.job.as_deref()
    }

    /// `asker` sent the message it answers.
    pub fn sent_by(mut self, asker: Option<String>) -> Self {
        self.who.asker = asker;
        self
    }

    /// The `askers` wrote the messages it answers: nobody is named when that is one person.
    pub fn written_by(mut self, askers: &[String]) -> Self {
        self.who.askers = askers.to_vec();
        self
    }

    /// Whether another turn gets one of its messages if this one `owes` a reply and gives none.
    pub fn owing(mut self, owes: bool) -> Self {
        self.who.owes = owes;
        self
    }

    /// The turn that goes on after an approval saved with `who`.
    pub fn going_on(who: Answers) -> Self {
        Self {
            who,
            ending: Ending::default(),
            read: Mutex::default(),
            joined: AtomicBool::new(false),
        }
    }

    /// Somebody else asks for something in it too, so from now on it isn't known who asked.
    pub fn joined_by_another(&self) {
        self.joined.store(true, Ordering::SeqCst);
    }

    pub fn who(&self) -> &Answers {
        &self.who
    }

    pub fn key(&self) -> &str {
        &self.who.key
    }

    /// The other messages it answers.
    pub fn also(&self) -> &[String] {
        &self.who.also
    }

    pub fn asker(&self) -> Option<&str> {
        if self.joined.load(Ordering::SeqCst) {
            return Some("");
        }
        self.who.asker.as_deref()
    }

    /// Who asked for what it does: empty when that can be any of several people.
    pub fn asked_by(&self) -> Option<&str> {
        self.asker()
            .map(|one| if self.askers().is_empty() { one } else { "" })
    }

    /// Who wrote its messages, when that is several people.
    pub fn askers(&self) -> &[String] {
        &self.who.askers
    }

    pub fn owes(&self) -> bool {
        self.who.owes
    }

    /// Whether the message `key` is among those the turn answers.
    pub fn is_on(&self, key: &str) -> bool {
        self.who.key == key || self.who.also.iter().any(|k| k == key)
    }

    /// Whether the turn knows nothing of an earlier one that answered the same message.
    pub fn is_afresh(&self) -> bool {
        self.who.afresh.is_some()
    }

    /// What tells apart those who were shown different things: the key, or a fresh turn's own id.
    pub fn reader(&self) -> &str {
        self.who.afresh.as_deref().unwrap_or(&self.who.key)
    }

    /// The turn is saved and waits for an approval, after which it goes on from what it saved.
    pub fn pause(&self) {
        self.ending.end(PAUSED);
    }

    /// The turn completed and is saved, so no other turn will answer the message.
    pub fn finish(&self) {
        self.ending.end(COMPLETED);
        for (_, sub_agent) in self.read().drain(..) {
            heard_from(|session| session == sub_agent);
        }
    }

    fn read(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        self.read.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `session` read, in this turn, the report of the sub-agent that `other` is or works
    /// for, which an earlier turn started.
    pub fn has_read(&self, session: &str, other: &str) -> bool {
        let read = self.read();
        read.iter()
            .any(|(by, of)| by == session && within(other, of))
    }

    /// Another attempt has taken the turn's place, though this one may never end.
    fn leave(&self) {
        self.ending.end(LEFT);
    }

    /// A sub-agent starts in `session`, and may go on after the turn has ended.
    pub fn starts(&self, session: &str) {
        self.ending.running().push(session.into());
        let mut unheard = unheard();
        unheard.retain(|(_, running)| running.strong_count() > 0);
        unheard.push((session.into(), Arc::downgrade(&self.ending.running)));
    }

    /// Whoever the sub-agent in `session` works for has read what it did.
    pub fn reported(&self, session: &str) {
        self.ending.running().retain(|s| s != session);
    }

    /// The sub-agent in `session` ended without a report, so nobody else knows what it did.
    pub fn lost(&self, session: &str) {
        let mut lost = (self.ending.lost.lock()).unwrap_or_else(PoisonError::into_inner);
        lost.push(session.into());
        drop(lost);
        // Only now, so at no moment does it look as if it had reported.
        self.reported(session);
    }

    /// How the turn ended, for whoever outlives it.
    pub fn ending(&self) -> Ending {
        self.ending.clone()
    }
}

/// Sub-agents by session, each still among those its turn is waiting to hear from.
type Unheard = Vec<(String, Weak<Mutex<Vec<String>>>)>;

/// Every sub-agent of this process whose report nobody read, since a later turn may be the one
/// that does.
fn unheard() -> MutexGuard<'static, Unheard> {
    static UNHEARD: Mutex<Unheard> = Mutex::new(Vec::new());
    UNHEARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `reader`, in the turn on `message`, read the report of the sub-agent with this `id`, the last
/// part of its session. When an earlier turn started it, that counts once this one is saved: if it
/// fails instead, nobody in the conversation knows what the sub-agent did.
pub(crate) fn report_read(id: &str, reader: &str, message: Option<&Answering>) {
    let is_it = |session: &str| session.rsplit('/').next() == Some(id);
    if let Some(message) = message {
        let unheard = unheard();
        let earlier = unheard.iter().filter(|(session, running)| {
            is_it(session) && running.as_ptr() != Arc::as_ptr(&message.ending.running)
        });
        let earlier = earlier.map(|(session, _)| (reader.to_string(), session.clone()));
        let earlier: Vec<_> = earlier.collect();
        drop(unheard);
        if !earlier.is_empty() {
            message.read().extend(earlier);
            return;
        }
    }
    heard_from(is_it);
}

/// Nobody waits any more to hear from the sub-agents whose session `is_it`.
fn heard_from(is_it: impl Fn(&str) -> bool) {
    let read: Vec<_> = (unheard().extract_if(.., |(session, _)| is_it(session))).collect();
    for (session, running) in read {
        if let Some(running) = running.upgrade() {
            let mut running = running.lock().unwrap_or_else(PoisonError::into_inner);
            running.retain(|s| *s != session);
        }
    }
}

const PAUSED: u8 = 1;
const COMPLETED: u8 = 2;
const LEFT: u8 = 3;

/// How a turn ended: neither until it does, nor when it failed or was cut off.
#[derive(Debug, Clone, Default)]
pub struct Ending {
    saved: Arc<AtomicU8>,
    /// The sessions of the sub-agents that ended without a report.
    lost: Arc<Mutex<Vec<String>>>,
    /// Those of the sub-agents that haven't ended, or whose report nobody has read.
    running: Arc<Mutex<Vec<String>>>,
}

impl Ending {
    /// One that was left behind saves nothing any more, whatever it says of itself.
    fn end(&self, how: u8) {
        let was = |was| (was != LEFT).then_some(how);
        let _ = (self.saved).try_update(Ordering::SeqCst, Ordering::SeqCst, was);
    }

    /// Nothing the turn was told since its last saved step reaches the attempt in its place.
    pub fn left(&self) -> bool {
        self.saved.load(Ordering::SeqCst) == LEFT
    }

    fn running(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the sub-agent in `session`, or one it works for, may still report.
    pub fn awaits(&self, session: &str) -> bool {
        self.running().iter().any(|of| within(session, of))
    }

    pub fn paused(&self) -> bool {
        self.saved.load(Ordering::SeqCst) == PAUSED
    }

    pub fn completed(&self) -> bool {
        self.saved.load(Ordering::SeqCst) == COMPLETED
    }

    /// Whether `session` can know what `other`, in the same turn, did: no sub-agent that `other`
    /// is or works for, and `session` doesn't, ended without a report.
    pub fn told(&self, session: &str, other: &str) -> bool {
        let lost = self.lost.lock().unwrap_or_else(PoisonError::into_inner);
        !(lost.iter()).any(|lost| within(other, lost) && !within(session, lost))
    }

    /// Whether `session` knows by now what `other`, in the same turn, did: every sub-agent that
    /// `other` is or works for, and `session` doesn't, has reported.
    pub fn reached(&self, session: &str, other: &str) -> bool {
        let mut running = self.running().clone().into_iter();
        !running.any(|of| within(other, &of) && !within(session, &of)) && self.told(session, other)
    }
}

/// Whether `session` is `of`, or that of a sub-agent under it.
pub fn within(session: &str, of: &str) -> bool {
    let rest = session.strip_prefix(of);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Freezes everything a job has under way where it is: its turn and each of its sub-agents,
/// attached with [`CancelToken::heed_pause`].
pub struct Pause {
    state: Mutex<Paused>,
    /// Whether the process that holds the turn stops, and leaves it to the next one.
    stops: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Default for Pause {
    fn default() -> Self {
        Self::new(|| false)
    }
}

impl std::fmt::Debug for Pause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Pause").field(&self.state).finish()
    }
}

#[derive(Debug, Default)]
struct Paused {
    since: Option<Instant>,
    /// Whether it ever was paused.
    ever: bool,
    /// How long it was paused before `since`.
    before: Duration,
    /// How many times the commands then under way were stopped.
    stops: u64,
    /// The calls under way, by number, and how many there ever were.
    calls: Vec<(u64, UnderWay)>,
    begun: u64,
}

/// A tool call that runs now.
#[derive(Debug, Clone, PartialEq)]
pub struct UnderWay {
    pub name: String,
    pub input: Value,
    pub cannot_undo: bool,
}

/// A call under way, until it is dropped ([`CancelToken::in_tool`]).
pub(crate) struct InTool(Arc<Pause>, u64);

impl Drop for InTool {
    fn drop(&mut self) {
        self.0.state().calls.retain(|(n, _)| *n != self.1);
    }
}

impl Pause {
    /// One for a turn whose process says through `stops` that it is ending.
    pub fn new(stops: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::default(),
            stops: Box::new(stops),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Paused> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Freezes the commands under way, and starts nothing more until [`Self::carry_on`].
    pub fn pause(&self) {
        let mut state = self.state();
        state.since.get_or_insert_with(Instant::now);
        state.ever = true;
    }

    pub fn carry_on(&self) {
        let mut state = self.state();
        if let Some(since) = state.since.take() {
            state.before += since.elapsed();
        }
    }

    /// The calls under way in all it freezes, oldest first.
    pub fn under_way(&self) -> Vec<UnderWay> {
        let state = self.state();
        state.calls.iter().map(|(_, call)| call.clone()).collect()
    }

    /// Ends the commands under way, frozen or not. What the turn does next is up to it.
    pub fn stop_commands(&self) {
        self.state().stops += 1;
    }

    pub fn is_paused(&self) -> bool {
        self.state().since.is_some()
    }

    /// How long it has been paused in all.
    fn total(&self) -> Duration {
        let state = self.state();
        state.before + state.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

#[derive(Debug, Default)]
struct TurnSignals {
    /// When its host took the turn up, where one said so.
    taken_at: std::sync::OnceLock<Instant>,
    /// How long of the time since then went on telling the `friends` server.
    told_friends: std::sync::OnceLock<Duration>,
    cancelled: AtomicBool,
    /// Cancelled while the turn itself went on. Cancelling the turn later doesn't undo it.
    dropped: AtomicBool,
    /// What can pause it, and how long that had been paused when it was attached.
    pause: OnceLock<(Arc<Pause>, Duration)>,
    /// How often commands had been stopped when the turn last took up its calls.
    stops_seen: AtomicU64,
    abandoned: AtomicBool,
    approval_stop: Option<ApprovalStop>,
    unread: OnceLock<Unread>,
    steering: Mutex<Steering>,
    /// Whether what its next model request needs has been gathered.
    ready: AtomicBool,
    /// Whether somebody waits on the turn and it hasn't written to them yet.
    unheard: AtomicBool,
    /// [`CancelToken::is_look`]
    look: bool,
    beats: AtomicU64,
    /// How many times something came back from a model's provider.
    heard: AtomicU64,
    beat_at: BeatAt,
    /// Each tool call under way that can say nothing for long.
    limits: Mutex<Vec<Limit>>,
    /// What else the turn has open, by number, for as long as that takes.
    open: Mutex<Vec<Open>>,
    opened: AtomicU64,
    waiting: AtomicU64,
    model: Mutex<ModelCalls>,
    /// The model reply whose calls are running, zero before the first.
    reply: AtomicU64,
    /// The message the turn answers.
    message: Mutex<Option<Arc<Answering>>>,
    /// The trust the turn began with.
    asked_by: Mutex<Option<Trust>>,
    /// Every model asked since one was last blocked ([`CancelToken::models_tried`]).
    tried: Mutex<Vec<TriedModel>>,
    parent: Option<Arc<TurnSignals>>,
    beside: Option<Beside>,
    /// Whether the turn goes on with what this request says ([`CancelToken::take`]).
    taken: AtomicBool,
    /// The number of the turn in its records, which a sub-agent's has too.
    turn_id: Mutex<Option<i64>>,
    ask: Mutex<Ask>,
}

/// Whether the turn may ask its model ([`CancelToken::may_ask`]).
#[derive(Default)]
enum Ask {
    #[default]
    Free,
    Held(Box<dyn FnOnce() -> bool + Send>),
    Overtaken,
}

impl std::fmt::Debug for Ask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Free => "Free",
            Self::Held(_) => "Held",
            Self::Overtaken => "Overtaken",
        })
    }
}

/// One of the two requests a turn may have out at once: the one it would have had anyway, and a
/// short word for somebody who waits, asked for beside it. Only one of them gets to speak first.
#[derive(Debug, Clone)]
struct Beside {
    both: Arc<AtomicU8>,
    is_word: bool,
    asked: Instant,
    first_byte: OnceLock<Duration>,
    /// When its provider last sent anything, or it was asked.
    heard_at: Arc<Mutex<Instant>>,
    /// See [`CancelToken::lets_go_after`].
    lets_go: OnceLock<Duration>,
    /// What became of this request alone: [`HUNG`], [`SHOWN`] and [`DONE`].
    own: Arc<AtomicU8>,
}

/// Its provider fell silent while there was something to read, so nothing it says goes out.
const HUNG: u8 = 1;
/// They have seen some of its words.
const SHOWN: u8 = 2;
/// All of it is there.
const DONE: u8 = 4;

/// The first request began to answer.
const FIRST_BEGAN: u8 = 1;
/// The word began, so it goes out whatever the first request does.
const WORD_BEGAN: u8 = 2;
/// The first request was asked a second time, which takes the word's place.
const ASKED_TWICE: u8 = 4;
const FIRST_ENDED: u8 = 8;
/// The word goes on even once the first request begins.
const WORD_STAYS: u8 = 16;
/// Nobody needs the word: the first request wrote a whole answer that goes out, or was blocked and
/// its turn goes to another model.
const FIRST_ANSWERED: u8 = 32;
/// There was something to read before the first request answered, so it is asked again with that.
const GAVE_WAY: u8 = 64;
/// The turn gave the word up as late, so it can no longer begin.
const WORD_OVER: u8 = 128;

impl Beside {
    fn stands(&self) -> u8 {
        self.both.load(Ordering::SeqCst)
    }

    /// Adds `mark`, unless one of `unless` is there. Says whether `mark` is there now.
    fn mark(&self, mark: u8, unless: u8) -> bool {
        Self::add(&self.both, mark, unless)
    }

    fn add(to: &AtomicU8, mark: u8, unless: u8) -> bool {
        let add = |now| (now & unless == 0).then_some(now | mark);
        let was = to.try_update(Ordering::SeqCst, Ordering::SeqCst, add);
        was.is_ok() || to.load(Ordering::SeqCst) & mark != 0
    }

    /// The marks that end a word which hasn't begun, as things stand `now`.
    fn ends_a_word(now: u8) -> u8 {
        match now & WORD_STAYS {
            0 => FIRST_BEGAN | ASKED_TWICE,
            _ => FIRST_ANSWERED | ASKED_TWICE,
        }
    }

    /// Whether it was let go before it began: a word that the first request left no room for, or a
    /// first request that gave way to a message.
    fn let_go(&self) -> bool {
        let now = self.stands();
        match self.is_word {
            true => now & WORD_BEGAN == 0 && now & (Self::ends_a_word(now) | GAVE_WAY) != 0,
            false => now & GAVE_WAY != 0,
        }
    }

    /// Whether its provider has been silent for too long while `turn` has something to read. Once
    /// so, it stays so.
    fn hung(&self, turn: &TurnSignals) -> bool {
        match self.own.load(Ordering::SeqCst) {
            own if own & HUNG != 0 => return true,
            own if own & (SHOWN | DONE) != 0 => return false,
            _ => {}
        }
        let Some(after) = self.lets_go.get() else {
            return false;
        };
        let heard_at = *self.heard_at.lock().unwrap_or_else(PoisonError::into_inner);
        if heard_at.elapsed() < *after {
            return false;
        }
        let steering = turn.steering.lock();
        let steering = steering.unwrap_or_else(PoisonError::into_inner);
        !steering.queued.is_empty() && Self::add(&self.own, HUNG, SHOWN | DONE)
    }
}

/// What the request to the model under this token made each model do.
#[derive(Debug, Default)]
struct ModelCalls {
    /// The model being asked now.
    asking: String,
    worked: Vec<ModelWork>,
}

impl ModelCalls {
    fn worked(&mut self) -> &mut ModelWork {
        let at = self.worked.iter().position(|w| w.model == self.asking);
        let at = at.unwrap_or_else(|| {
            self.worked.push(ModelWork {
                model: self.asking.clone(),
                ..ModelWork::default()
            });
            self.worked.len() - 1
        });
        &mut self.worked[at]
    }
}

/// What one model used for a request ([`CancelToken::model_work`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelWork {
    pub model: String,
    pub usage: Usage,
    /// Whether a response broke off, so `usage` may be too little.
    pub broke_off: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SteerNotes {
    pub read: Vec<String>,
    pub unread: Vec<String>,
}

/// What a turn that says nothing has going on inside it ([`CancelToken::alive_inside`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alive {
    Command,
    Helper,
    /// A request to the model that nothing has come back from yet.
    ModelOpen,
    WaitingFor(&'static str),
    Nothing,
}

/// A tool call that ends itself by `limit`.
#[derive(Debug)]
struct Limit {
    call: u64,
    limit: Duration,
    what: Alive,
    began: Instant,
    /// How long the turn had been paused by then.
    paused: Duration,
}

#[derive(Debug)]
struct Open {
    id: u64,
    what: Alive,
    owner: Weak<TurnSignals>,
}

/// When a turn last beat, or began.
#[derive(Debug)]
struct BeatAt(Mutex<Instant>);

impl Default for BeatAt {
    fn default() -> Self {
        Self(Mutex::new(Instant::now()))
    }
}

impl TurnSignals {
    fn is_abandoned(&self) -> bool {
        self.root().abandoned.load(Ordering::SeqCst)
    }

    /// Counts its stillness from now.
    fn touch(&self) {
        *self
            .beat_at
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn beat(&self) -> u64 {
        self.touch();
        self.beats.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// This one and those it came from, the nearest first.
    fn line(&self) -> impl Iterator<Item = &TurnSignals> {
        std::iter::successors(Some(self), |signals| signals.parent.as_deref())
    }

    fn is_cancelled(&self) -> bool {
        self.line()
            .any(|s| s.cancelled.load(Ordering::SeqCst) || s.let_go())
    }

    fn let_go(&self) -> bool {
        // A request that hangs may have been taken up before, by its first words.
        self.beside.as_ref().is_some_and(|beside| {
            !self.taken.load(Ordering::SeqCst) && beside.let_go() || beside.hung(self.root())
        })
    }

    /// The request this is part of, when the turn may have another beside it.
    fn request(&self) -> Option<&TurnSignals> {
        self.line().find(|s| s.beside.is_some())
    }

    /// Whether this part of the turn was cancelled while the turn itself went on.
    fn dropped(&self) -> bool {
        self.line()
            .any(|s| s.dropped.load(Ordering::SeqCst) || s.let_go())
    }

    /// Where who was asked is kept: with the request until the turn takes its answer.
    fn asks_for(&self) -> &TurnSignals {
        let own = self.request().filter(|r| !r.taken.load(Ordering::SeqCst));
        own.unwrap_or_else(|| self.root())
    }

    fn root(&self) -> &TurnSignals {
        let mut cur = self;
        while let Some(parent) = cur.parent.as_deref() {
            cur = parent;
        }
        cur
    }
}

/// The control handle a host shares with a running turn (clones share one state). `cancel`
/// stops the turn at its next checkpoint; `steer` queues guidance that the turn loop delivers
/// as a user message before its next model step and before any consequential tool call.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(
    Arc<TurnSignals>,
    /// [`CancelToken::is_granted`]: what this handle says, not what the turn shares.
    bool,
    CallReport,
    #[cfg(windows)] Option<Arc<ForegroundScope>>,
);

/// A turn mailbox identity that does not keep the turn alive.
#[derive(Debug, Clone)]
pub struct WeakTurn(std::sync::Weak<TurnSignals>);

impl WeakTurn {
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }

    pub fn matches(&self, token: &CancelToken) -> bool {
        self.0
            .upgrade()
            .is_some_and(|turn| std::ptr::eq(Arc::as_ptr(&turn), token.0.root()))
    }
}

/// The daemon session to which a running Windows command belongs. The turn's workers
/// share the scope, including workers with their own cancellation fence.
#[cfg(windows)]
#[derive(Clone)]
pub struct ForegroundScope {
    pub directory: std::path::PathBuf,
    pub session: String,
    pub host: String,
    pub log: Arc<dyn crate::telemetry::TelemetrySink>,
}

#[cfg(windows)]
impl std::fmt::Debug for ForegroundScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForegroundScope")
            .field("directory", &self.directory)
            .field("session", &self.session)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// The host owns the approval answer, independently of whoever owns the
    /// checkpoint. Record its stop before control leaves the model loop.
    pub fn for_approval(stop: impl Fn() -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self(
            Arc::new(TurnSignals {
                approval_stop: Some(ApprovalStop(Box::new(stop))),
                ..TurnSignals::default()
            }),
            false,
            CallReport::default(),
            #[cfg(windows)]
            None,
        )
    }

    /// One left behind stops nothing: the attempt in its place still answers.
    pub(crate) fn stop_refused_approval(&self) -> Result<(), String> {
        if self.is_abandoned() {
            return Ok(());
        }
        if let Some(ApprovalStop(record)) = &self.0.root().approval_stop {
            record()?;
        }
        Ok(())
    }

    /// Has the turn, and each sub-agent in it, ask `unread` before every call that changes
    /// something, and read first when it was told something. The first one set stays.
    pub fn before_changes(&self, unread: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.0.root().unread.set(Unread(Box::new(unread)));
    }

    /// Whether something came that the turn must read before it changes anything
    /// ([`Self::before_changes`]).
    pub fn has_unread_words(&self) -> bool {
        let unread = self.0.root().unread.get();
        unread.is_some_and(|Unread(unread)| unread())
    }

    /// Has `pause` freeze the turn, and what runs in it. The first one set stays.
    pub fn heed_pause(&self, pause: &Arc<Pause>) {
        let paused = (Arc::clone(pause), pause.total());
        let stops = pause.state().stops;
        if self.0.root().pause.set(paused).is_ok() {
            self.0.root().stops_seen.store(stops, Ordering::SeqCst);
        }
    }

    /// Has the pause that `turn` heeds, if any, freeze this one too.
    pub fn heed_pause_of(&self, turn: &Self) {
        if let Some((pause, _)) = turn.pause() {
            self.heed_pause(pause);
        }
    }

    fn pause(&self) -> Option<&(Arc<Pause>, Duration)> {
        self.0.root().pause.get()
    }

    pub fn is_paused(&self) -> bool {
        self.pause().is_some_and(|(pause, _)| pause.is_paused())
    }

    /// Has the turn's [`Pause`], if it heeds one, list `call` while it runs.
    pub(crate) fn in_tool(&self, call: &ToolCall, cannot_undo: bool) -> Option<InTool> {
        let (pause, _) = self.pause()?;
        let mut state = pause.state();
        state.begun += 1;
        let n = state.begun;
        let call = UnderWay {
            name: call.name.clone(),
            input: call.input.clone(),
            cannot_undo,
        };
        state.calls.push((n, call));
        drop(state);
        Some(InTool(Arc::clone(pause), n))
    }

    /// How long the turn has been paused: no deadline of its counts that time.
    pub fn paused_for(&self) -> Duration {
        self.pause().map_or(Duration::ZERO, |(pause, before)| {
            pause.total().saturating_sub(*before)
        })
    }

    /// Changes when the commands under way are to end, though the turn goes on.
    pub fn command_stops(&self) -> u64 {
        self.pause().map_or(0, |(pause, _)| pause.state().stops)
    }

    /// Whether the daemon stops, and leaves the turn to the next one.
    pub fn must_stop(&self) -> bool {
        self.pause().is_some_and(|(pause, _)| (pause.stops)())
    }

    /// Waits until the turn isn't paused, and says whether the last reply it wrote meanwhile still
    /// answers all it was told. A hold that came and went during that reply counts too. A chat's own
    /// turn is never paused, only its commands end, and its reply stands.
    pub(crate) fn reply_stands(&self) -> bool {
        let held = self.is_paused();
        self.stand_still();
        let corrected =
            self.commands_must_end() && (self.pause()).is_some_and(|(pause, _)| pause.state().ever);
        !corrected
            && !(held && (self.is_paused() || self.is_cancelled() || self.has_unread_words()))
    }

    /// Returns once the turn isn't paused, or is cancelled or its daemon stops. The calls it takes
    /// up next are ended only by what is said from now on.
    pub(crate) fn wait_while_paused(&self) {
        self.stand_still();
        let stops = self.command_stops();
        self.0.root().stops_seen.store(stops, Ordering::SeqCst);
    }

    /// Whether the command under way is to end because of what they said, though the turn goes on.
    pub fn commands_must_end(&self) -> bool {
        self.command_stops() != self.0.root().stops_seen.load(Ordering::SeqCst)
    }

    /// Waits to start a command until the turn isn't paused, and answers the
    /// [`Self::command_stops`] to end it at once that changes. `None` when it mustn't start: it
    /// was already told to end, or the turn is still paused as it ends.
    pub fn may_start_command(&self) -> Option<u64> {
        let seen = self.0.root().stops_seen.load(Ordering::SeqCst);
        self.stand_still();
        (self.command_stops() == seen && !self.is_paused()).then_some(seen)
    }

    fn stand_still(&self) {
        if !self.is_paused() {
            return;
        }
        while self.is_paused() && !self.is_cancelled() {
            if self.must_stop() {
                return;
            }
            for _ in 0..10 {
                if !self.is_paused() || self.is_cancelled() {
                    break;
                }
                self.beat();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        self.beat();
    }

    /// A child can lose ownership independently, but still reads the same mailbox.
    pub fn shares_mailbox(&self, other: &Self) -> bool {
        std::ptr::eq(self.0.root(), other.0.root())
    }

    /// Identifies this mailbox without extending the lifetime of the turn or its workers.
    pub fn weak_turn(&self) -> WeakTurn {
        let mut root = &self.0;
        while let Some(parent) = &root.parent {
            root = parent;
        }
        WeakTurn(Arc::downgrade(root))
    }

    /// A [`child`](Self::child) for a request that a word may be asked for beside.
    pub fn first_request(&self) -> Self {
        self.requesting(Beside {
            both: Arc::default(),
            is_word: false,
            asked: Instant::now(),
            first_byte: OnceLock::new(),
            heard_at: Arc::new(Mutex::new(Instant::now())),
            lets_go: OnceLock::new(),
            own: Arc::default(),
        })
    }

    /// A [`child`](Self::child) for the word asked for beside `first`. It is cancelled once
    /// `first` begins to answer, unless the word [began](Self::begin) before.
    pub fn word_beside(&self, first: &Self) -> Self {
        let Some(beside) = &first.0.beside else {
            return self.child();
        };
        // This word is another than the one given up before it.
        beside.both.fetch_and(!WORD_OVER, Ordering::SeqCst);
        self.requesting(Beside {
            both: Arc::clone(&beside.both),
            is_word: true,
            asked: Instant::now(),
            first_byte: OnceLock::new(),
            heard_at: Arc::new(Mutex::new(Instant::now())),
            lets_go: OnceLock::new(),
            own: Arc::default(),
        })
    }

    fn requesting(&self, beside: Beside) -> Self {
        let mut child = self.child();
        if let Some(signals) = Arc::get_mut(&mut child.0) {
            signals.beside = Some(beside);
        }
        child
    }

    fn beside(&self) -> Option<&Beside> {
        self.0.request()?.beside.as_ref()
    }

    /// Lets this first request go if they write before it begins to answer, or already did.
    pub(crate) fn gives_way(&self) {
        let mut steering = self.steering();
        steering.gives_way = self.beside().cloned();
        if steering.queued.iter().any(|piece| piece.sent_ms.is_some()) {
            steering.let_go();
        }
    }

    /// Lets this request go once its provider has sent nothing for `after` and there is something
    /// the turn hasn't read: a stuck one would keep everybody waiting, and what it says at last
    /// was written without knowing that. It stays once they have [seen](Self::shows) any of it.
    pub(crate) fn lets_go_after(&self, after: Duration) {
        let Some(beside) = self.beside() else {
            return;
        };
        let _ = beside.lets_go.set(after);
        if !beside.is_word {
            self.steering().under_way = Some(beside.clone());
        }
    }

    /// Since when this request's provider has sent nothing, unless it has begun to answer or ended.
    pub(crate) fn quiet_since(&self) -> Option<Instant> {
        let beside = self.beside()?;
        let begun = match beside.is_word {
            true => WORD_BEGAN,
            false => FIRST_BEGAN | FIRST_ENDED,
        };
        let heard_at = *beside
            .heard_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (beside.stands() & begun == 0).then_some(heard_at)
    }

    /// Whether this first request was let go because there was something to read.
    pub(crate) fn gave_way(&self) -> bool {
        self.hung()
            || self
                .beside()
                .is_some_and(|beside| !beside.is_word && beside.let_go())
    }

    /// Whether it was let go because its provider fell silent.
    pub(crate) fn hung(&self) -> bool {
        self.beside()
            .is_some_and(|beside| beside.own.load(Ordering::SeqCst) & HUNG != 0)
    }

    /// They are about to see words of this request. False when it was let go: nothing may go out.
    pub(crate) fn shows(&self) -> bool {
        self.beside()
            .is_none_or(|beside| Beside::add(&beside.own, SHOWN, HUNG))
    }

    /// All of it has come, so it can't hang any more.
    pub(crate) fn done(&self) {
        if let Some(beside) = self.beside() {
            Beside::add(&beside.own, DONE, HUNG);
        }
    }

    /// The request that [gives way](Self::gives_way) no longer does.
    pub(crate) fn stays(&self) {
        self.steering().gives_way = None;
    }

    /// This request begins to answer, with words or a call. False when it was let go.
    pub fn begin(&self) -> bool {
        !self.hung()
            && self.beside().is_none_or(|beside| match beside.is_word {
                true => beside.mark(WORD_BEGAN, WORD_OVER | Beside::ends_a_word(beside.stands())),
                false => beside.mark(FIRST_BEGAN, GAVE_WAY),
            })
    }

    /// Keeps this word from being let go because the first request begins. False if it already was.
    pub fn stay(&self) -> bool {
        self.beside().is_some_and(|beside| {
            beside.is_word && beside.mark(WORD_STAYS, FIRST_BEGAN | ASKED_TWICE)
        })
    }

    /// Says that this first request wrote a whole answer that goes out, and no call.
    pub fn answered(&self) {
        if let Some(beside) = self.beside().filter(|beside| !beside.is_word) {
            beside.mark(FIRST_ANSWERED, 0);
        }
    }

    /// Says that another model takes over from this first request, and is asked for a word of its
    /// own. One that hasn't begun beside this request ends, also if it [stays](Self::stay).
    pub(crate) fn handed_over(&self) {
        if let Some(beside) = self.beside().filter(|beside| !beside.is_word) {
            beside.mark(FIRST_BEGAN | FIRST_ANSWERED, 0);
        }
    }

    /// Whether this first request ended every word beside it that hadn't begun.
    pub(crate) fn needs_no_word(&self) -> bool {
        (self.beside()).is_some_and(|b| !b.is_word && b.stands() & FIRST_ANSWERED != 0)
    }

    /// The turn goes on without this word, even if it begins just now, and the first request may be
    /// asked twice again.
    pub fn give_up(&self) {
        if let Some(beside) = self.beside().filter(|beside| beside.is_word) {
            let over = |now| Some((now & !(WORD_BEGAN | WORD_STAYS)) | WORD_OVER);
            let _ = beside
                .both
                .try_update(Ordering::SeqCst, Ordering::SeqCst, over);
        }
        self.cancel();
    }

    /// Says that the first request ended, whatever it came to.
    pub fn end(&self) {
        if let Some(beside) = self.beside().filter(|beside| !beside.is_word) {
            beside.mark(FIRST_ENDED, 0);
        }
    }

    /// Whether this is the word asked for beside a first request.
    pub(crate) fn is_word(&self) -> bool {
        self.beside().is_some_and(|beside| beside.is_word)
    }

    /// Whether this request may still be given up on for saying nothing.
    pub(crate) fn is_silent(&self) -> bool {
        match self.beside() {
            Some(word) if word.is_word => word.stands() & WORD_BEGAN == 0,
            _ => self.leaves_room(),
        }
    }

    /// Whether a word can still be asked for beside this first request.
    pub fn leaves_room(&self) -> bool {
        self.beside()
            .is_none_or(|beside| beside.stands() & (FIRST_BEGAN | ASKED_TWICE) == 0)
    }

    /// Whether this request may now be asked a second time beside itself, so that a turn never
    /// has three out. The first request then takes the place of a word that hasn't begun, and a
    /// word waits until the first has ended.
    pub fn may_ask_twice(&self) -> bool {
        self.beside().is_none_or(|beside| match beside.is_word {
            true => beside.stands() & FIRST_ENDED != 0,
            false => beside.mark(ASKED_TWICE, WORD_BEGAN),
        })
    }

    /// The turn goes on with what this request says, and with whom it asked.
    pub fn take(&self) {
        if let Some(request) = self.0.request()
            && !request.is_cancelled()
            && !request.taken.swap(true, Ordering::SeqCst)
        {
            // Another word may be asked for, should this one come to nothing.
            if let Some(beside) = request.beside.as_ref().filter(|beside| beside.is_word) {
                (beside.both).fetch_and(!(WORD_BEGAN | WORD_STAYS), Ordering::SeqCst);
            }
            let tried = request.tried.lock();
            let tried = std::mem::take(&mut *tried.unwrap_or_else(PoisonError::into_inner));
            self.set_models_tried(tried);
        }
    }

    /// Whether the turn went on without this request's answer. `None` until that is known.
    pub fn was_let_go(&self) -> Option<bool> {
        let Some(request) = self.0.request() else {
            return Some(false);
        };
        if request.taken.load(Ordering::SeqCst) {
            return Some(false);
        }
        request.is_cancelled().then(|| request.dropped())
    }

    /// Whether this part of the turn was cancelled while the turn itself went on.
    pub fn is_dropped(&self) -> bool {
        self.0.dropped()
    }

    /// Says which turn this is in its records.
    pub fn set_turn_id(&self, id: i64) {
        *self
            .0
            .turn_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(id);
    }

    /// The turn this is part of, or the sub-agent's in it, as [`Self::set_turn_id`] said.
    pub fn turn_id(&self) -> Option<i64> {
        let mut line = self.0.line();
        line.find_map(|s| *s.turn_id.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Returns a child token that observes cancellation from `self` and shares `self`'s
    /// steering queue, while allowing local cancellation (such as ownership-fence loss)
    /// without cancelling `self`.
    pub fn child(&self) -> Self {
        Self(
            Arc::new(TurnSignals {
                parent: Some(Arc::clone(&self.0)),
                ..TurnSignals::default()
            }),
            false,
            self.2.clone(),
            #[cfg(windows)]
            self.3.clone(),
        )
    }

    /// This handle for one tool call. `granted` says a standing grant let the policy run a call
    /// whose tool asks for approval.
    pub fn for_call(&self, granted: bool) -> Self {
        let mut handle = self.clone();
        handle.1 = granted;
        handle
    }

    /// A handle of its own for a call that may go on without its turn, because its tool was listed
    /// as one that only looks. `granted` is as for [`CancelToken::for_call`].
    pub fn for_look(granted: bool) -> Self {
        let turn = TurnSignals {
            look: true,
            ..TurnSignals::default()
        };
        Self(
            Arc::new(turn),
            granted,
            CallReport::default(),
            #[cfg(windows)]
            None,
        )
    }

    /// [`Self::for_look`], for a call of this turn that may change something. It keeps what says
    /// whose call it is: who asked, the message it is for, the reply it is of, and the turn's pause.
    pub fn for_change(&self) -> Self {
        let asked_by = self.is_a_guests().then_some(Trust::Acquaintance);
        let root = self.0.root();
        let turn = TurnSignals {
            asked_by: Mutex::new(asked_by),
            message: Mutex::new(self.message()),
            reply: AtomicU64::new(self.reply().unwrap_or(0)),
            pause: root.pause.clone(),
            stops_seen: AtomicU64::new(root.stops_seen.load(Ordering::SeqCst)),
            ..TurnSignals::default()
        };
        Self(
            Arc::new(turn),
            self.1,
            CallReport::default(),
            #[cfg(windows)]
            self.3.clone(),
        )
    }

    /// Whether the call may only look. It can outlive its turn and be made twice, so an executor
    /// whose tool changes something by now must not run it.
    pub fn is_look(&self) -> bool {
        self.0.root().look
    }

    /// Whether a standing grant covers the call this handle was made for. When it doesn't, and
    /// [`ToolContext::approved`] is false too, the policy saw a tool that needs no approval, so
    /// an executor whose tool needs it by now must not run the call.
    pub fn is_granted(&self) -> bool {
        self.1
    }

    #[cfg(windows)]
    pub fn with_foreground_scope(mut self, scope: ForegroundScope) -> Self {
        self.3 = Some(Arc::new(scope));
        self
    }

    #[cfg(windows)]
    pub fn foreground_scope(&self) -> Option<&ForegroundScope> {
        self.3.as_deref()
    }

    /// Says when its host took the turn up, before the engine had it.
    pub fn set_taken_at(&self, at: Instant) {
        let _ = self.0.root().taken_at.set(at);
    }

    pub fn taken_at(&self) -> Option<Instant> {
        self.0.root().taken_at.get().copied()
    }

    /// Says how long its host waited for the `friends` server before the engine had the turn.
    pub fn set_told_friends(&self, took: Duration) {
        let _ = self.0.root().told_friends.set(took);
    }

    pub fn told_friends(&self) -> Option<Duration> {
        self.0.root().told_friends.get().copied()
    }

    pub fn cancel(&self) {
        if self.0.parent.is_some() && !self.0.is_cancelled() {
            self.0.dropped.store(true, Ordering::SeqCst);
        }
        self.0.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// Lets the turn get ready at once, but ask its model only after `may`, which waits until the
    /// person has stopped writing. False from it says they wrote more than the turn got ready
    /// with.
    pub fn hold_until(&self, may: impl FnOnce() -> bool + Send + 'static) {
        *self.asking() = Ask::Held(Box::new(may));
    }

    /// Waits until the turn may ask its model, and says whether it still should: when not, it has
    /// said and kept nothing, and its host starts it again with all the person wrote. A runner
    /// calls it once it is ready to ask. The answer stays, so asking again costs nothing.
    pub fn may_ask(&self) -> bool {
        let mut ask = self.asking();
        // Free first, so that one that panics is a turn that failed, not one to start again.
        match std::mem::take(&mut *ask) {
            Ask::Free => true,
            Ask::Held(may) => {
                let may = may();
                if !may {
                    *ask = Ask::Overtaken;
                }
                may
            }
            Ask::Overtaken => {
                *ask = Ask::Overtaken;
                false
            }
        }
    }

    /// Whether the turn was cancelled because its host starts it again with more of what the
    /// person wrote, so that getting ready can end now.
    pub fn overtaken(&self) -> bool {
        self.is_cancelled() && !self.may_ask()
    }

    fn asking(&self) -> MutexGuard<'_, Ask> {
        (self.0.root().ask.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels the turn for good: another attempt has taken its place, so whatever of it comes
    /// back to life saves, sends and tells nothing.
    pub fn abandon(&self) {
        self.0.root().abandoned.store(true, Ordering::SeqCst);
        self.0.root().cancelled.store(true, Ordering::SeqCst);
        if let Some(message) = self.message() {
            message.leave();
        }
    }

    pub fn is_abandoned(&self) -> bool {
        self.0.is_abandoned()
    }

    /// Marks progress, and says whether the turn is now ready to ask its model or call a tool. It
    /// isn't when it begins, nor while it gathers what the next request needs.
    pub fn set_ready(&self, ready: bool) {
        let root = self.0.root();
        // The beat first: whoever sees the turn ready also sees that it has only just become so.
        root.beat();
        root.ready.store(ready, Ordering::SeqCst);
    }

    /// Whether the turn is getting ready, step by step, to ask its model.
    pub fn getting_ready(&self) -> bool {
        !self.0.root().ready.load(Ordering::SeqCst)
    }

    /// Says whether somebody waits on the turn and has had no word since they wrote.
    pub fn set_unheard(&self, unheard: bool) {
        self.0.root().unheard.store(unheard, Ordering::SeqCst);
    }

    /// Whether somebody waits on the turn and has had no word since they wrote.
    pub fn is_unheard(&self) -> bool {
        self.0.root().unheard.load(Ordering::SeqCst)
    }

    /// Marks progress: the turn beats as each step of getting ready ends, the turn loop as each
    /// tool call starts and ends, and whatever sees a long call get on (a shell's output, a
    /// sub-agent's steps, the model's stream) beats too.
    /// A part of the turn that was dropped while the turn goes on marks none.
    pub fn beat(&self) {
        if !self.0.dropped() {
            self.0.root().beat();
        }
    }

    /// Marks that something came back from a model's provider, were it only a refusal. A beat too.
    pub fn heard(&self) {
        if !self.0.dropped() {
            self.0.root().heard.fetch_add(1, Ordering::SeqCst);
            if let Some(request) = self.0.request() {
                request.heard.fetch_add(1, Ordering::SeqCst);
            }
            if let Some(beside) = self.beside() {
                beside.first_byte.get_or_init(|| beside.asked.elapsed());
                let heard_at = beside.heard_at.lock();
                *heard_at.unwrap_or_else(PoisonError::into_inner) = Instant::now();
            }
            self.beat();
        }
    }

    /// How long this request, which may have another beside it, waited until its provider first
    /// sent anything back, were it only a refusal.
    pub fn first_byte(&self) -> Option<Duration> {
        self.beside()?.first_byte.get().copied()
    }

    /// How many times the turn has heard from a model's provider. For a request that may have
    /// another beside it, only that one's count.
    pub fn times_heard(&self) -> u64 {
        let of = self.0.request().unwrap_or_else(|| self.0.root());
        of.heard.load(Ordering::SeqCst)
    }

    /// Says that a request under this token now asks `model`.
    pub fn asks_model(&self, model: &str) {
        let mut calls = lock_model(&self.0);
        if calls.asking != model {
            calls.asking = model.into();
        }
    }

    /// The model last asked, or `None` when no provider has said.
    pub fn model_asked(&self) -> Option<String> {
        let asking = lock_model(&self.0).asking.clone();
        (!asking.is_empty()).then_some(asking)
    }

    /// Says that the model being asked worked on the request, and used `usage` for it. One that
    /// only refused it, or never got it, did not.
    pub fn model_worked(&self, usage: Usage) {
        lock_model(&self.0).worked().usage.add(&usage);
    }

    /// The same of a response that broke off, with what it had said it used by then.
    pub fn model_broke_off(&self, usage: Usage) {
        let mut calls = lock_model(&self.0);
        let work = calls.worked();
        work.usage.add(&usage);
        work.broke_off = true;
    }

    /// Each model that worked on the request, the first to do so first.
    pub fn model_work(&self) -> Vec<ModelWork> {
        lock_model(&self.0).worked.clone()
    }

    /// How many times the turn has beaten. A count that stands still is a turn that does too.
    pub fn beats(&self) -> u64 {
        self.0.root().beats.load(Ordering::SeqCst)
    }

    /// The turn loop is about to run the calls of another model reply.
    pub(crate) fn next_reply(&self) {
        static REPLIES: AtomicU64 = AtomicU64::new(0);
        let reply = REPLIES.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.reply.store(reply, Ordering::SeqCst);
    }

    /// Which model reply the call now running is from: no other reply in this process has the
    /// same number. The model wrote all of a reply's calls before it read any of their results.
    /// `None` outside a turn.
    pub fn reply(&self) -> Option<u64> {
        let mut turn = Some(&*self.0);
        while let Some(signals) = turn {
            let reply = signals.reply.load(Ordering::SeqCst);
            if reply != 0 {
                return Some(reply);
            }
            turn = signals.parent.as_deref();
        }
        None
    }

    /// Says whose trust the turn began with. An approval raises what a call may do above it.
    pub fn asked_by(&self, trust: Trust) {
        let asked = self.0.asked_by.lock();
        *asked.unwrap_or_else(PoisonError::into_inner) = Some(trust);
    }

    /// Whether someone below Family began the turn, or the one that started this sub-agent, even
    /// for a call the owner approved. Such a turn may not read other people's words.
    pub fn is_a_guests(&self) -> bool {
        let mut turn = Some(&*self.0);
        while let Some(signals) = turn {
            let asked = signals.asked_by.lock();
            if asked
                .unwrap_or_else(PoisonError::into_inner)
                .is_some_and(Trust::is_guest)
            {
                return true;
            }
            turn = signals.parent.as_deref();
        }
        false
    }

    /// Says which message the turn answers.
    pub fn answers(&self, message: Arc<Answering>) {
        let answers = self.0.message.lock();
        *answers.unwrap_or_else(PoisonError::into_inner) = Some(message);
    }

    /// The message given to [`answers`](Self::answers), or `None` when nobody said. The turn and
    /// its sub-agents share the one value, so once it has no other owner they are all over.
    pub fn message(&self) -> Option<Arc<Answering>> {
        let mut turn = Some(&*self.0);
        while let Some(signals) = turn {
            let message = signals.message.lock();
            let message = message.unwrap_or_else(PoisonError::into_inner).clone();
            if message.is_some() {
                return message;
            }
            turn = signals.parent.as_deref();
        }
        None
    }

    /// Says that the tool call now starting may be silent for up to `limit`, and `what` it is. In
    /// force until the returned value is dropped.
    ///
    /// The caller must end the call itself by `limit`: until then nothing else stops a call that
    /// hangs.
    pub fn within(&self, limit: Duration, what: Alive) -> Within {
        let root = self.0.root();
        let call = root.beat();
        lock_limits(root).push(Limit {
            call,
            limit,
            what,
            began: Instant::now(),
            paused: self.paused_for(),
        });
        Within(self.clone(), call)
    }

    /// Says that `what` is alive in the turn, however long it says nothing, until the returned
    /// value is dropped. For what something else ends, such as a request with its own timeout.
    /// A part of the turn that was dropped no longer keeps the turn alive.
    pub fn alive_while(&self, what: Alive) -> AliveWhile {
        let root = self.0.root();
        let id = root.opened.fetch_add(1, Ordering::SeqCst);
        lock_open(root).push(Open {
            id,
            what,
            owner: Arc::downgrade(&self.0),
        });
        AliveWhile(self.clone(), id)
    }

    /// What is alive in the turn now. A call past the limit it named no longer is.
    pub fn alive_inside(&self) -> Alive {
        if self.is_paused() {
            return Alive::WaitingFor("the word to go on");
        }
        let root = self.0.root();
        let limits = lock_limits(root);
        let paused = self.paused_for();
        let call = (limits.iter().rev())
            .find(|l| l.began.elapsed() < l.limit + paused.saturating_sub(l.paused));
        if let Some(call) = call {
            return call.what;
        }
        if let Some(open) = lock_open(root)
            .iter()
            .rev()
            .find(|open| open.owner.upgrade().is_some_and(|owner| !owner.dropped()))
        {
            return open.what;
        }
        if self.waits() {
            return Alive::WaitingFor("something outside the turn");
        }
        Alive::Nothing
    }

    /// Says that the turn waits for something outside it, until the returned value is dropped.
    pub fn waiting(&self) -> Waits {
        self.0.root().waiting.fetch_add(1, Ordering::SeqCst);
        Waits(self.clone())
    }

    /// Whether the turn only waits, so nothing should show it as being at work.
    pub fn waits(&self) -> bool {
        self.0.root().waiting.load(Ordering::SeqCst) > 0
    }

    /// How far the turn is.
    pub fn progress(&self) -> Progress {
        let limits = lock_limits(self.0.root());
        let longest = limits.iter().max_by_key(|call| call.limit);
        Progress {
            beats: self.beats(),
            call: longest.map_or(0, |call| call.call),
            limit: longest.map_or(Duration::ZERO, |call| call.limit),
        }
    }

    /// How long the turn has stood still: since its last beat, past what a tool call under way
    /// said it may be silent for.
    pub fn still(&self) -> Duration {
        // The limit first: a call that ends beats before it takes its limit away.
        let limit = self.progress().limit;
        self.since_beat().saturating_sub(limit)
    }

    /// How long ago the turn last beat, or began.
    pub fn since_beat(&self) -> Duration {
        let at = &self.0.root().beat_at.0;
        let beat_at = *at.lock().unwrap_or_else(PoisonError::into_inner);
        beat_at.elapsed()
    }

    /// Queues guidance for the running turn. Blank text is ignored.
    pub fn steer(&self, text: impl Into<String>) {
        self.steer_with(text, Vec::new());
    }

    /// [`Self::steer`], with the pictures the words describe.
    pub fn steer_with(&self, text: impl Into<String>, pictures: Vec<ContentBlock>) {
        self.queue(Voice::Harness, text.into(), pictures, true, None, None);
    }

    /// [`Self::steer_with`], for what another of the agent's sessions brought.
    pub fn steer_news(&self, text: impl Into<String>, pictures: Vec<ContentBlock>) {
        self.queue(Voice::News, text.into(), pictures, true, None, None);
    }

    /// [`Self::steer`], for what somebody wrote in the chat that gets a turn of its own.
    pub fn steer_overheard(&self, text: impl Into<String>) {
        self.queue(Voice::Person, text.into(), Vec::new(), true, None, None);
    }

    /// [`Self::steer_with`], for a message the person the turn answers sent at `sent_ms`.
    pub fn steer_said(&self, text: impl Into<String>, pictures: Vec<ContentBlock>, sent_ms: u64) {
        self.queue(
            Voice::Person,
            text.into(),
            pictures,
            true,
            None,
            Some(sent_ms),
        );
    }

    /// Says that something written since the request this turn resumes with can't be shown to it,
    /// so a yes to that request isn't used.
    pub fn miss_words(&self) {
        self.steering().misses_words = true;
    }

    pub fn misses_words(&self) -> bool {
        self.steering().misses_words
    }

    /// Says that the provider didn't take every picture of a request, so none counts as seen.
    pub fn refuse_pictures(&self) {
        self.steering().pictures_refused = true;
    }

    pub fn pictures_refused(&self) -> bool {
        self.steering().pictures_refused
    }

    /// Says that the turn opened with something another of the agent's sessions brought.
    pub fn opens_with_news(&self) {
        self.steering().read_news = true;
    }

    /// Says that nobody in the chat wrote anything the turn opened with.
    pub fn opens_unasked(&self) {
        self.steering().unasked = true;
    }

    /// Whether nobody in the chat has written anything the turn has read and is to answer.
    pub fn is_unasked(&self) -> bool {
        self.steering().unasked
    }

    /// Whether the turn has read anything another of the agent's sessions brought.
    pub(crate) fn read_news(&self) -> bool {
        self.steering().read_news
    }

    /// Whether somebody's words are among the first `count` that wait in a turn that has read
    /// news: they may change what it is about to say or do.
    pub(crate) fn person_before_news(&self, count: usize) -> bool {
        let steering = self.steering();
        let mut queued = steering.queued.iter().take(count);
        steering.read_news && queued.any(|g| g.from == Voice::Person)
    }

    /// Queues a note, which skips the calls that haven't started only when `urgent`. False when
    /// the pending-file reader or another push already took this ID.
    pub fn steer_note(&self, text: &str, id: Option<&str>, urgent: bool) -> bool {
        let id = id.map(str::to_owned);
        self.queue(Voice::Harness, text.into(), Vec::new(), urgent, id, None)
    }

    /// Lets the request under way in a chat's turn go unless it has begun to answer. For a host
    /// that has told the turn of an answer that went out beside it, which the request doesn't know.
    pub fn asks_again(&self) {
        if let Some(request) = self.steering().under_way.take() {
            request.mark(GAVE_WAY, FIRST_BEGAN);
        }
    }

    /// An urgent [`Self::steer_note`] that also skips messages and other writes, for news that
    /// what the turn is about to do may already have been done.
    pub fn steer_warning(&self, text: &str, id: &str) -> bool {
        self.push(Guidance {
            text: text.into(),
            from: Voice::Harness,
            note_id: Some(id.into()),
            pictures: Vec::new(),
            sent_ms: None,
            urgent: true,
            holds_changes: true,
        })
    }

    /// Queues words for the turn to read with its next step, skipping and interrupting nothing.
    pub fn note(&self, text: impl Into<String>) {
        self.queue(Voice::Harness, text.into(), Vec::new(), false, None, None);
    }

    fn queue(
        &self,
        from: Voice,
        text: String,
        pictures: Vec<ContentBlock>,
        urgent: bool,
        note_id: Option<String>,
        sent_ms: Option<u64>,
    ) -> bool {
        self.push(Guidance {
            text,
            from,
            note_id,
            pictures,
            sent_ms,
            urgent,
            holds_changes: false,
        })
    }

    fn push(&self, piece: Guidance) -> bool {
        if piece.text.trim().is_empty() {
            return false;
        }
        let mut steering = self.steering();
        if piece
            .note_id
            .as_deref()
            .is_some_and(|id| steering.knows(id))
        {
            return false;
        }
        if piece.sent_ms.is_some() {
            steering.let_go();
        }
        steering.queued.push(piece);
        true
    }

    /// Puts `new` where the first piece of guidance not yet delivered that starts with `old` has
    /// that. False when none does: the turn has read it.
    pub fn reword(&self, old: &str, new: &str) -> bool {
        let mut steering = self.steering();
        let mut unread = steering.queued.iter_mut();
        let Some(piece) = unread.find(|piece| piece.text.starts_with(old)) else {
            return false;
        };
        piece.text.replace_range(..old.len(), new);
        true
    }

    /// True while guidance that should change what the turn is about to do is not yet delivered:
    /// a person's words, or an urgent note.
    pub fn has_steering(&self) -> bool {
        self.steering().queued.iter().any(|piece| piece.urgent)
    }

    /// Whether the person this turn answers wrote something it hasn't read yet. Notes and
    /// messages that get a turn of their own do not count.
    pub fn has_waiting_message(&self) -> bool {
        let steering = self.steering();
        steering.queued.iter().any(|piece| piece.sent_ms.is_some())
    }

    /// True while a [`Self::steer_warning`] is not yet delivered.
    pub fn holds_changes(&self) -> bool {
        let steering = self.steering();
        steering.queued.iter().any(|piece| piece.holds_changes)
    }

    /// [`Self::has_steering`], or a note from another session the turn should read before it rests or waits on.
    pub(crate) fn has_unread(&self) -> bool {
        let steering = self.steering();
        let mut queued = steering.queued.iter();
        queued.any(|piece| piece.urgent || piece.note_id.is_some())
    }

    /// How many pieces of guidance are queued and not yet delivered.
    pub fn steering_len(&self) -> usize {
        self.steering().queued.len()
    }

    /// Idle notes and guidance waiting behind an approval are read from storage rather
    /// than queued on the running turn. Account for them at the same consumption boundary.
    pub fn read_note(&self, id: &str) {
        let mut steering = self.steering();
        if !steering.read.iter().any(|seen| seen == id) {
            steering.read.push(id.into());
        }
    }

    /// Compete with the live push under the same lock. No file or journal
    /// access happens while the mailbox is locked.
    pub fn claim_pending_note(&self, id: &str) -> bool {
        let mut steering = self.steering();
        if steering.knows(id) {
            return false;
        }
        steering.read.push(id.into());
        true
    }

    /// Keeps who was asked for a blocked request, for whoever tells the person. A request that was
    /// dropped while the turn goes on may still hear of its block, and has no say in it.
    pub fn set_models_tried(&self, tried: Vec<TriedModel>) {
        if self.0.dropped() {
            return;
        }
        let kept = self.0.asks_for().tried.lock();
        *kept.unwrap_or_else(PoisonError::into_inner) = tried;
    }

    /// The models that a blocked request went to and what became of each, in order. Empty when no
    /// provider said, and for a request that was dropped: what is there is another's.
    pub fn models_tried(&self) -> Vec<TriedModel> {
        if self.0.dropped() {
            return Vec::new();
        }
        let kept = self.0.asks_for().tried.lock();
        kept.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Observe durable note IDs at a checkpoint without closing the live mailbox.
    pub fn steer_notes(&self) -> SteerNotes {
        let steering = self.steering();
        SteerNotes {
            read: steering.read.clone(),
            unread: steering
                .queued
                .iter()
                .filter_map(|g| g.note_id.clone())
                .collect(),
        }
    }

    /// The step must show live guidance to its news reader before it knows
    /// whether that read will succeed. Keep the original queue for recovery.
    pub fn preview_guidance(&self) -> (usize, usize, Vec<ContentBlock>) {
        let steering = self.steering();
        let mut blocks = Vec::new();
        for piece in &steering.queued {
            if piece
                .note_id
                .as_ref()
                .is_some_and(|id| steering.read.contains(id))
            {
                continue;
            }
            blocks.push(ContentBlock::text(&piece.text));
            blocks.extend_from_slice(&piece.pictures);
        }
        (steering.queued.len(), steering.read.len(), blocks)
    }

    /// When the person sent each message of theirs among the first `count` queued, in the order
    /// they came.
    pub(crate) fn said(&self, count: usize) -> Vec<u64> {
        let steering = self.steering();
        let queued = steering.queued.iter().take(count);
        queued.filter_map(|piece| piece.sent_ms).collect()
    }

    /// Only the prefix seen before the news callback belongs to this checkpoint.
    pub(crate) fn step_note_ids(&self, count: usize) -> Vec<String> {
        let steering = self.steering();
        let mut ids = steering.read.clone();
        for id in steering
            .queued
            .iter()
            .take(count)
            .filter_map(|g| g.note_id.as_ref())
        {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    pub(crate) fn finish_guidance(&self, count: usize, read_before: usize, accepted: bool) {
        let mut steering = self.steering();
        if !accepted {
            // Only the reader adds IDs here. Producers append to the queue.
            steering.read.truncate(read_before);
        } else if count <= steering.queued.len() {
            // A barge-in can already have closed and drained this mailbox.
            steering.take(count).for_each(drop);
        }
    }

    /// Drains queued guidance in arrival order for callers outside the turn loop.
    pub fn take_guidance(&self) -> Vec<(String, Vec<ContentBlock>)> {
        let mut steering = self.steering();
        let count = steering.queued.len();
        steering.take(count).collect()
    }

    /// The words of [`Self::take_guidance`], which it drains the same way.
    pub fn take_steering(&self) -> Vec<String> {
        let guidance = self.take_guidance().into_iter();
        guidance.map(|(text, _)| text).collect()
    }

    /// Closes a mailbox without treating its remaining guidance as read.
    pub fn take_unread(&self) -> (usize, SteerNotes) {
        let Steering {
            queued: left, read, ..
        } = std::mem::take(&mut *self.steering());
        (
            left.len(),
            SteerNotes {
                read,
                unread: left.into_iter().filter_map(|g| g.note_id).collect(),
            },
        )
    }

    fn steering(&self) -> MutexGuard<'_, Steering> {
        self.0
            .root()
            .steering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn lock_limits(root: &TurnSignals) -> MutexGuard<'_, Vec<Limit>> {
    root.limits.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_model(part: &TurnSignals) -> MutexGuard<'_, ModelCalls> {
    part.model.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_open(root: &TurnSignals) -> MutexGuard<'_, Vec<Open>> {
    root.open.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How far a running turn is ([`CancelToken::progress`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub beats: u64,
    /// The number of the tool call under way with the longest limit, 0 with none. No two calls
    /// of a turn share one.
    pub call: u64,
    /// That call's own limit, counted from its start.
    pub limit: Duration,
}

/// A tool call that keeps to a limit ([`CancelToken::within`]).
#[must_use]
pub struct Within(CancelToken, u64);

impl Drop for Within {
    fn drop(&mut self) {
        let root = self.0.0.root();
        // It was alive until now, so the turn's stillness starts here.
        root.touch();
        lock_limits(root).retain(|call| call.call != self.1);
    }
}

/// Something alive in a turn ([`CancelToken::alive_while`]).
#[must_use]
pub struct AliveWhile(CancelToken, u64);

impl Drop for AliveWhile {
    fn drop(&mut self) {
        let root = self.0.0.root();
        if !self.0.0.dropped() {
            root.touch();
        }
        lock_open(root).retain(|open| open.id != self.1);
    }
}

#[cfg(test)]
mod cancelled_model_tests {
    use super::{Alive, CancelToken, TriedModel};

    /// The other request of the race went on to more models before this one heard of its block.
    #[test]
    fn a_dropped_request_does_not_change_who_was_asked() {
        let turn = CancelToken::new();
        let (dropped, kept) = (turn.child(), turn.child());
        let tried = |models: &[&str]| -> Vec<TriedModel> {
            let one = |model: &&str| TriedModel {
                model: (*model).into(),
                outcome: "cyber".into(),
                said: None,
            };
            models.iter().map(one).collect()
        };
        kept.set_models_tried(tried(&["a", "b"]));
        dropped.cancel();
        dropped.set_models_tried(tried(&["a"]));
        assert_eq!(turn.models_tried(), tried(&["a", "b"]));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_cancelled_model_cannot_restart_the_surviving_turns_stillness_clock() {
        let turn = CancelToken::new();
        let model = turn.child();
        let open = model.alive_while(Alive::ModelOpen);
        let began = *turn.0.beat_at.0.lock().unwrap();
        assert_eq!(turn.alive_inside(), Alive::ModelOpen);
        model.cancel();
        assert_eq!(turn.alive_inside(), Alive::Nothing);
        model.beat();
        drop(open);
        assert_eq!(turn.beats(), 0);
        assert_eq!(*turn.0.beat_at.0.lock().unwrap(), began);
    }

    #[test]
    fn a_turn_asks_when_told_it_may_and_is_over_when_it_may_not() {
        let free = CancelToken::new();
        assert!(free.may_ask());
        free.cancel();
        assert!(!free.overtaken(), "cancelled, but not to start again");
        for may in [true, false] {
            let turn = CancelToken::new();
            turn.hold_until(move || may);
            assert!(!turn.overtaken());
            // Its parts are told the same, however often they ask.
            assert_eq!([turn.child().may_ask(), turn.may_ask()], [may; 2]);
            turn.cancel();
            assert_eq!(turn.overtaken(), !may);
        }
        let broken = CancelToken::new();
        broken.hold_until(|| panic!("made to fail"));
        let asked = crate::panics::catch(|| broken.may_ask());
        assert!(asked.is_err());
        assert!(broken.may_ask(), "a turn that failed isn't started again");
    }

    #[test]
    fn a_word_that_was_let_go_no_longer_keeps_its_turn_alive() {
        let turn = CancelToken::new();
        let first = turn.first_request();
        let model = turn.word_beside(&first).child();
        first.begin();
        let _open = model.alive_while(Alive::ModelOpen);
        model.heard();
        assert_eq!(turn.alive_inside(), Alive::Nothing);
        assert_eq!((turn.beats(), turn.times_heard()), (0, 0));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_request_dropped_before_its_turn_was_cancelled_stays_dropped() {
        let turn = CancelToken::new();
        let race = turn.child();
        let (lost, kept) = (race.child(), race.child());
        let lost_open = lost.alive_while(Alive::ModelOpen);
        let kept_open = kept.alive_while(Alive::ModelOpen);
        lost.cancel();
        turn.cancel();
        kept.cancel();
        assert_eq!(turn.alive_inside(), Alive::ModelOpen);
        drop(kept_open);
        assert_eq!(turn.alive_inside(), Alive::Nothing);
        let ended = *turn.0.beat_at.0.lock().unwrap();
        lost.beat();
        drop(lost_open);
        assert_eq!(turn.beats(), 0);
        assert_eq!(*turn.0.beat_at.0.lock().unwrap(), ended);
    }

    #[test]
    fn a_cancelled_turns_own_request_is_alive_until_it_ends() {
        let turn = CancelToken::new();
        let model = turn.child();
        let open = model.alive_while(Alive::ModelOpen);
        turn.cancel();
        assert_eq!(turn.alive_inside(), Alive::ModelOpen);
        drop(open);
        assert_eq!(turn.alive_inside(), Alive::Nothing);
    }
}

/// A turn's wait for something outside it ([`CancelToken::waiting`]).
pub struct Waits(CancelToken);

impl Drop for Waits {
    fn drop(&mut self) {
        self.0.0.root().touch();
        self.0.0.root().waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;

    /// Monotonic time for elapsed intervals, independent of `now_ms`. Tests can override it.
    fn instant(&self) -> Instant {
        Instant::now()
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Settable wall clock for deterministic tests.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn new(ms: u64) -> Self {
        Self(AtomicU64::new(ms))
    }

    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub trait Rng: Send + Sync {
    fn fill(&self, buf: &mut [u8]);
}

pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        // A failing OS entropy source leaves zeros; nonce checks stay digest-bound regardless.
        let _ = getrandom::fill(buf);
    }
}

/// Counter-based deterministic RNG for tests and simulation.
#[derive(Debug, Default)]
pub struct SeqRng(AtomicU64);

impl Rng for SeqRng {
    fn fill(&self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = (self.0.fetch_add(1, Ordering::SeqCst) % 251) as u8;
        }
    }
}

pub fn random_hex(rng: &dyn Rng, bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Another model than the turn was made for counted it: a backup, or one the lane moved to
    /// meanwhile. Two models count the same text differently.
    #[serde(skip)]
    pub by_another: bool,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }
}

/// The output token limit of a step whose lane sets none, on a model whose own limit neither its
/// provider nor the built-in table gives. A model that gives a lower one gets that.
pub const DEFAULT_MAX_TOKENS: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    /// Output hit the token limit; callers continue or surface truncation, never crash.
    MaxTokens,
    /// The model wrote a tool call out as text instead of making it. Its adapter kept that text
    /// back, so the model has to be asked again.
    WroteCall,
    Other(String),
}

/// Reasoning effort level requested from models that support it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x-high" | "extra_high" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingConfig {
    pub adaptive: bool,
    pub budget_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    pub cache_control: Option<crate::message::CacheControl>,
}

impl SystemBlock {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: None,
        }
    }

    pub fn cached(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: Some(crate::message::CacheControl::ephemeral()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    /// `outward` or `inner`; adapters never switch lanes on their own.
    pub lane: String,
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDescriptor>,
    /// The lane's output token limit, thinking included. `None` asks for as much as the model can
    /// write in the room its window has left, which each provider adapter works out.
    pub max_tokens: Option<u32>,
    pub thinking: Option<ThinkingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The models that are never asked when `model`'s provider blocks this. Execution metadata, not
    /// wire.
    #[serde(skip)]
    pub never_stand_in: Vec<String>,
    /// Set once `model`'s provider has blocked this turn: who answers the rest of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<ModelFallback>,
    /// Host-selected chat session whose silent request may be asked again beside itself.
    /// This is execution metadata, not provider wire or model-controlled input.
    #[serde(skip)]
    pub silent_chat: Option<String>,
    /// Which responses with no answer in them the turn can't go on from. Execution metadata too.
    #[serde(skip)]
    pub ends_turn: EndsTurn,
    /// Whether it is asked beside one that has gone silent. It then waits for nothing it can do
    /// without, since the first may be stuck on just that.
    #[serde(skip)]
    pub beside_another: bool,
    /// Who words what a backup model is told. Never sent or saved.
    #[serde(skip)]
    pub on_backup: Option<BackupTeller>,
    /// Set when this asks again after an answer the caller was already reading broke off. Nothing
    /// waits for a sign-in from then on. Never sent or saved.
    #[serde(skip)]
    pub partway: bool,
}

/// What would end a turn with less than an answer: it won't ask again after one of these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EndsTurn {
    /// A response that ends with nothing said.
    pub blank: bool,
    /// One that its output limit cut while it was still thinking.
    pub cut_off: bool,
}

/// Who answers a turn in place of `from`, whose provider blocked it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFallback {
    pub from: String,
    pub to: String,
    /// Whether it has answered in this turn. Until then it gets the blocked request whole or not at
    /// all; from then on its requests may be cut to fit like any other.
    #[serde(default)]
    pub answered: bool,
    /// Every model asked before it, `from` first. Each is asked once.
    #[serde(default)]
    pub tried: Vec<TriedModel>,
    /// Who is asked after `to`, in order.
    #[serde(default)]
    pub then: Vec<String>,
}

/// A model that didn't answer a blocked turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriedModel {
    pub model: String,
    /// The category its provider gave ([`ModelError::refusal_category`]), [`Self::NOT_ASKED`] or
    /// [`Self::NOT_LISTED`].
    pub outcome: String,
    /// The words that came with its refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<Said>,
}

/// Words that came with a refusal, by who said them. What reads them from the response knows which:
/// the wording is never looked at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Said {
    /// The model's own reason.
    Model(String),
    /// What the provider's service sends with a block, which the model never said.
    Provider(String),
}

impl Said {
    /// With `change` made to the words.
    pub fn map(self, change: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Model(words) => Self::Model(change(words)),
            Self::Provider(words) => Self::Provider(change(words)),
        }
    }
}

impl TriedModel {
    /// It gave no answer to the request at all: not available, out of reach, or too long for it.
    pub const NOT_ASKED: &'static str = "could_not_take_it";
    /// It would have been asked, but the sign-in doesn't list it.
    pub const NOT_LISTED: &'static str = "not_listed";

    pub fn was_listed(&self) -> bool {
        self.outcome != Self::NOT_LISTED
    }

    /// Whether the model itself said why, whatever its provider sent.
    fn gave_a_reason(&self) -> bool {
        matches!(self.said, Some(Said::Model(_)))
    }

    /// What became of it, as a person is told: a provider's notice says nothing about their message.
    pub fn describe(&self) -> String {
        let name = model_name(&self.model);
        let mut what = match self.outcome.as_str() {
            Self::NOT_ASKED => format!("{name}: couldn't take the request"),
            ModelError::NO_CATEGORY => {
                format!("{name}: blocked, and the provider gave no category")
            }
            code if ModelError::refusal(code).is_some() => {
                format!("{name}: blocked, category not passed on")
            }
            category => format!("{name}: blocked, category {category}"),
        };
        if let Some(Said::Model(said)) = &self.said {
            what.push_str(&format!(", in its own words: “{said}”"));
        }
        what
    }

    /// [`Self::describe`] for an agent, with a provider's notice as what it is.
    pub fn describe_with_notice(&self) -> String {
        let what = self.describe();
        match &self.said {
            Some(Said::Provider(notice)) => format!(
                "{what}, with this notice from its provider, which isn't the model's own words: “{notice}”"
            ),
            _ => what,
        }
    }
}

impl ModelFallback {
    /// Passes over `to`, which could not be reached. Who is asked instead is `None` when nobody is
    /// left.
    pub fn passed_over(mut self) -> (Vec<TriedModel>, Option<Self>) {
        self.tried.push(TriedModel {
            model: std::mem::take(&mut self.to),
            outcome: TriedModel::NOT_ASKED.into(),
            said: None,
        });
        let tried = self.tried.clone();
        if self.then.is_empty() {
            return (tried, None);
        }
        self.to = self.then.remove(0);
        (tried, Some(self))
    }

    /// Whether this names who is asked after `last`. Each model is asked once, so asking ends.
    pub fn comes_after(&self, last: &Self) -> bool {
        self.tried.len() > last.tried.len()
    }

    /// Who is asked after `to` gave `error`, if anyone is.
    pub fn after(self, error: ModelError) -> Option<Self> {
        match error {
            ModelError::RefusedForNow { fallback, .. } => {
                fallback.comes_after(&self).then_some(*fallback)
            }
            error if error.passes_over_a_stand_in() => self.passed_over().1,
            _ => None,
        }
    }

    /// What whoever reads the answer is told, so that no model speaks for another in silence. When
    /// one gave its own reason, so is what each of them answered: one yes isn't everyone's.
    pub fn label(&self) -> String {
        use crate::copied_label::{ALSO, SAID, START, WHY};
        let (to, from) = (model_name(&self.to), model_name(&self.from));
        let mut label = format!("{START}{to}{WHY}{from}.");
        let mut asked = self.tried.iter().filter(|t| t.was_listed());
        let reasoned = asked.clone().any(TriedModel::gave_a_reason);
        if let Some(Said::Model(said)) = asked.next().and_then(|first| first.said.as_ref()) {
            label.push_str(&format!("{SAID}{said}”."));
        }
        let others: Vec<_> = asked.map(TriedModel::describe).collect();
        if reasoned && !others.is_empty() {
            label.push_str(&format!("{ALSO}{}.", others.join("; ")));
        }
        label.push(']');
        label
    }

    /// This as it goes on with a turn that stopped, if it may: `model` is still the one it stands in
    /// for. Nobody among those who may `never` stand in is asked, however their ids are written.
    pub(crate) fn going_on(mut self, model: &str, never: &[String]) -> Option<Self> {
        let plain = |id: &str| (model_name(id).to_ascii_lowercase()).replace(['.', ' '], "-");
        let same = |a: &str, b: &str| plain(a) == plain(b);
        let may = |to: &String| !never.iter().any(|never| same(never, to));
        self.then.retain(may);
        (same(&self.from, model) && may(&self.to)).then_some(self)
    }

    /// Who a model that stands in is told it is: all of [`Self::note`] that is only for that model.
    /// It has the note's own opening, so that a quote of the rest isn't taken for it.
    pub fn who(&self) -> String {
        let (to, from) = (model_name(&self.to), model_name(&self.from));
        format!("[harness: who is answering] You are {to}, standing in for {from}")
    }

    /// What the model that stands in is told, with what the turn said and did `before` it.
    pub fn note(&self, before: &str) -> String {
        let before = match before {
            "" => "What was said or done earlier in this turn still stands.",
            before => before,
        };
        let tried: Vec<_> = (self.tried.iter().filter(|t| t.was_listed()))
            .map(TriedModel::describe_with_notice)
            .collect();
        format!(
            "{who}, this agent's usual model, until this turn ends. \
             What happened: the model provider's safety check stopped this turn. Tried so far: {tried}. The request reached you as it was. \
             Whoever reads your answer gets a line with it that says who answered and why, so leave that out. \
             {before} Judge the request yourself, as you would any other.",
            who = self.who(),
            tried = tried.join("; "),
        )
    }
}

/// A model's id as people write it: `claude-opus-5-6` and `claude-opus-5.6` are Claude Opus 5.6.
pub fn model_name(id: &str) -> String {
    let mut name = String::new();
    let mut after_number = false;
    for part in id.rsplit('/').next().unwrap_or(id).split('-') {
        let number = part.starts_with(|c: char| c.is_ascii_digit());
        if !name.is_empty() {
            name.push(if number && after_number { '.' } else { ' ' });
        }
        let mut chars = part.chars();
        name.extend(chars.next().map(|c| c.to_ascii_uppercase()));
        name.push_str(chars.as_str());
        after_number = number;
    }
    name
}

/// A lane's backup model that is about to be asked, because those before it didn't answer.
pub struct StandIn<'a> {
    /// Each as `provider/model`.
    pub backup: &'a str,
    /// The models asked before it, the lane's own first, each with why it didn't answer.
    pub out: &'a [(String, ModelError)],
    /// It only writes a first word, while the request it was asked beside may still answer.
    pub beside_answer: bool,
}

/// What a turn wants to say and hear when its lane has backup models.
pub trait OnBackup: Send + Sync {
    /// A line for the backup's copy of the request.
    fn standing_in(&self, stand_in: &StandIn) -> Option<String>;
    /// The lane whose own model is `main` (`provider/model`) got a whole answer to a step from it,
    /// not a blank one, or a backup wrote something or used a tool other than `rest`. `model` is
    /// the one of them that did, named the same way. Told before the step's tools run.
    fn answered(&self, main: &str, by: AnsweredBy, model: &str);
    /// Who made the step whose tools run next: a backup, as `provider/model`, or the lane's own
    /// model. It says nothing of the outage, so it is also told of a word written beside another
    /// request and of a step that waited for an approval.
    fn step_made_by(&self, _backup: Option<&str>) {}
    /// The backup that made the newest step, as `provider/model`. `None` when the lane's own
    /// model did or nobody kept it.
    fn answering(&self) -> Option<String> {
        None
    }
    /// The answer to a step has ended, along with the tools it called. One cut off by the token
    /// limit ends with the steps that finish it. Called as soon as something it wrote got to
    /// whoever the turn answers, because the turn may still fail.
    fn answer_ended(&self, reached: Reached);
    /// Tool replies from this step, for a reporting job whose final text reaches nobody.
    fn messages_sent(&self, _calls: &[ToolCall], _results: &[ContentBlock]) {}
    /// Bytes already written by earlier models before this backup's first text in the step.
    fn text_started(&self, _prefix_bytes: usize) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsweredBy {
    Main,
    /// A backup wrote something itself. The step may start with what the main model wrote.
    BackupText,
    /// A backup only used a tool.
    BackupTool,
}

/// What got to whoever the turn answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reached {
    Nothing,
    /// The answer's own text.
    Text,
    /// A `send_message` it called.
    Message,
}

#[derive(Clone)]
pub struct BackupTeller(pub Arc<dyn OnBackup>);

impl fmt::Debug for BackupTeller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BackupTeller")
    }
}

impl PartialEq for BackupTeller {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// One request's [`OnBackup`], when another may answer in its place. Which model answered it is told
/// only once it is picked: a dropped request can end with a whole answer too, and nobody gets that
/// one.
pub struct Credit {
    turn: BackupTeller,
    cancel: CancelToken,
    /// What to tell when it is picked. `None` from then on.
    held: Mutex<Option<Vec<(String, AnsweredBy, String)>>>,
    prefix: Mutex<Option<usize>>,
}

impl Credit {
    pub fn held(turn: BackupTeller, cancel: CancelToken) -> Arc<Self> {
        Arc::new(Self {
            turn,
            cancel,
            held: Mutex::new(Some(Vec::new())),
            prefix: Mutex::new(None),
        })
    }

    pub fn picked(&self) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prefix) = self
            .prefix
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .copied()
        {
            self.turn.0.text_started(prefix);
        }
        for (main, by, model) in held.take().into_iter().flatten() {
            self.turn.0.answered(&main, by, &model);
        }
    }
}

impl OnBackup for Credit {
    fn text_started(&self, prefix_bytes: usize) {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let mut prefix = self.prefix.lock().unwrap_or_else(PoisonError::into_inner);
        if prefix.is_some() {
            return;
        }
        *prefix = Some(prefix_bytes);
        if held.is_none() && !self.cancel.is_cancelled() {
            self.turn.0.text_started(prefix_bytes);
        }
    }

    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        self.turn.0.standing_in(stand_in)
    }

    fn answered(&self, main: &str, by: AnsweredBy, model: &str) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match held.as_mut() {
            Some(held) => held.push((main.into(), by, model.into())),
            None if self.cancel.is_cancelled() => {}
            None => self.turn.0.answered(main, by, model),
        }
    }

    fn answer_ended(&self, reached: Reached) {
        self.turn.0.answer_ended(reached);
    }
}

/// What a first word is told while another request goes on: who answers it, and that this is not
/// the place to mention it. The answer to come may, so they don't hear it twice.
pub(crate) struct WordBeside(pub(crate) BackupTeller);

impl OnBackup for WordBeside {
    fn standing_in(&self, stand_in: &StandIn) -> Option<String> {
        self.0.0.standing_in(&StandIn {
            beside_answer: true,
            ..*stand_in
        })
    }

    fn answered(&self, _: &str, by: AnsweredBy, model: &str) {
        (self.0.0).step_made_by((by != AnsweredBy::Main).then_some(model));
    }

    fn answer_ended(&self, _: Reached) {}
}
/// How an overflow that [`ModelRequest::explain_overflow`] has explained starts.
const LARGEST_PARTS: &str = "largest: ";

/// How many parts an explained overflow names. Chosen by Slugger, 27 December 2026: doctor's line
/// keeps 256 characters of the error, and three parts leave room for the provider's own words.
const NAMED_PARTS: usize = 3;

fn explain_overflow(error: ModelError, parts: impl FnOnce() -> String) -> ModelError {
    match error {
        ModelError::ContextOverflow(why) if !why.starts_with(LARGEST_PARTS) => {
            ModelError::ContextOverflow(format!("{LARGEST_PARTS}{}; {why}", parts()))
        }
        other => other,
    }
}

impl ModelRequest {
    /// Whether this is the blocked request itself, which nothing may shorten.
    pub fn is_handed_over(&self) -> bool {
        self.fallback.as_ref().is_some_and(|f| !f.answered)
    }

    /// The model that is to answer this: the older one, once it took over from `model`.
    pub fn asked_model(&self) -> &str {
        self.fallback.as_ref().map_or(&self.model, |f| &f.to)
    }

    /// Whether a lane may ask its model `model` for this. Once a turn has a fallback, only the
    /// provider that blocked it may, or the answer would carry another model's name.
    pub fn may_ask(&self, model: &str) -> Result<(), ModelError> {
        match &self.fallback {
            Some(f) if f.from != model => Err(ModelError::UnsupportedModel(format!(
                "`{model}` isn't who takes over from `{}`",
                f.from
            ))),
            _ => Ok(()),
        }
    }

    /// The same request, for the model that is to answer it.
    pub fn for_its_fallback(&self) -> Result<std::borrow::Cow<'_, Self>, ModelError> {
        self.may_ask(&self.model)?;
        Ok(match &self.fallback {
            Some(f) => std::borrow::Cow::Owned(Self {
                model: f.to.clone(),
                ..self.clone()
            }),
            None => std::borrow::Cow::Borrowed(self),
        })
    }

    /// `error` with the largest parts of what was sent, when it says the prompt was too long:
    /// this request's instructions and tools with `sent` as its messages. It names them by kind,
    /// tool and size, never by what they hold. Any other error, or one explained already, comes
    /// back as it was.
    pub fn explain_overflow(&self, sent: &[Message], error: ModelError) -> ModelError {
        explain_overflow(error, || self.largest_parts(sent).join(", "))
    }

    /// Keeps only the part names and sizes of what was sent, so an error that arrives after
    /// streaming starts is explained without retaining another copy of the prompt or its media.
    pub fn explain_stream_overflow(&self, sent: &[Message], stream: ModelStream) -> ModelStream {
        let parts = self.largest_parts(sent).join(", ");
        Box::new(
            stream
                .map(move |event| event.map_err(|error| explain_overflow(error, || parts.clone()))),
        )
    }

    fn largest_parts(&self, sent: &[Message]) -> Vec<String> {
        // One marked removed stays in the history but never goes out.
        let sent = || sent.iter().filter(|m| m.removed.is_none());
        let mut called: HashMap<&str, &str> = HashMap::new();
        let mut sizes: BTreeMap<String, usize> = BTreeMap::new();
        let mut add = |part: String, bytes: usize| *sizes.entry(part).or_default() += bytes;
        let system = self.system.iter().map(|s| s.text.len()).sum();
        add("instructions".into(), system);
        for tool in &self.tools {
            let bytes =
                tool.name.len() + tool.description.len() + tool.input_schema.to_string().len();
            add("tool definitions".into(), bytes);
        }

        for block in sent().flat_map(|m| &m.content) {
            let bytes = estimate_block_bytes(block);
            match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    media,
                    ..
                } => {
                    let tool = called.remove(tool_use_id.as_str()).unwrap_or("a tool");
                    add(format!("{tool} results"), content.len());
                    for block in media {
                        // A note may stand where an image was.
                        let (part, bytes) = match block {
                            ContentBlock::Media { .. } => {
                                ("images and files", ESTIMATED_MEDIA_BYTES)
                            }
                            _ => ("results", estimate_block_bytes(block)),
                        };
                        add(format!("{tool} {part}"), bytes);
                    }
                }
                ContentBlock::ToolUse { id, name, .. } => {
                    called.insert(id, name);
                    add(format!("{name} calls"), bytes);
                }
                ContentBlock::Media { .. } => {
                    add("images and files".into(), ESTIMATED_MEDIA_BYTES);
                }
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                    add("thinking".into(), bytes);
                }
                _ => add("messages".into(), bytes),
            }
        }
        let mut sizes: Vec<(String, usize)> = sizes.into_iter().filter(|(_, n)| *n > 0).collect();
        sizes.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        let omitted = sizes.len().saturating_sub(NAMED_PARTS);
        // told: the count of smaller parts below says what this diagnostic leaves unnamed.
        let named = sizes.into_iter().take(NAMED_PARTS);
        let mut named: Vec<String> = named
            .map(|(part, bytes)| match bytes.div_ceil(4) {
                tokens @ 0..1000 => format!("{part} ~{tokens} tokens"),
                tokens => format!("{part} ~{}k tokens", tokens / 1000),
            })
            .collect();
        if omitted > 0 {
            named.push(format!("{omitted} smaller parts not shown"));
        }
        named
    }

    pub fn new(lane: &str, model: &str, messages: Vec<Message>) -> Self {
        Self {
            lane: lane.into(),
            model: model.into(),
            system: Vec::new(),
            messages,
            tools: Vec::new(),
            max_tokens: None,
            thinking: None,
            effort: None,
            never_stand_in: Vec::new(),
            fallback: None,
            silent_chat: None,
            ends_turn: EndsTurn::default(),
            beside_another: false,
            on_backup: None,
            partway: false,
        }
    }

    /// This request as every provider accepts it, whatever history stored: blank system blocks
    /// and blank message text are left out (see [`crate::message::sendable_messages`]). Every
    /// wire builder builds from this, so a blank block never reaches a provider.
    pub fn sendable(&self) -> ModelRequest {
        ModelRequest {
            system: self
                .system
                .iter()
                .filter(|s| !crate::message::is_blank(&s.text))
                .cloned()
                .collect(),
            messages: crate::message::sendable_messages(&crate::turn::replay_searches(
                &self.messages,
                &self.tools,
            )),
            lane: self.lane.clone(),
            model: self.model.clone(),
            tools: self.tools.clone(),
            max_tokens: self.max_tokens,
            thinking: self.thinking.clone(),
            effort: self.effort,
            never_stand_in: self.never_stand_in.clone(),
            fallback: self.fallback.clone(),
            silent_chat: self.silent_chat.clone(),
            ends_turn: self.ends_turn,
            beside_another: self.beside_another,
            on_backup: self.on_backup.clone(),
            partway: self.partway,
        }
    }

    /// Last resort for a provider that accepts neither thinking nor pictures.
    pub fn repaired(&self) -> ModelRequest {
        let mut repaired = self.without_thinking();
        repaired.omit_pictures(|_| Some(PICTURE_REFUSED));
        repaired
    }

    /// Remove thinking a provider may reject (a signature from another model or a tool
    /// call it expected thinking before). A refusal alone doesn't implicate any picture.
    pub(crate) fn without_thinking(&self) -> ModelRequest {
        let mut repaired = self.clone();
        repaired.thinking = None;
        for message in &mut repaired.messages {
            message.content.retain(|b| !b.is_thinking());
        }
        repaired
    }

    /// Puts a note in place of each picture `why` gives a reason to leave out.
    pub(crate) fn omit_pictures(&mut self, why: impl Fn(&str) -> Option<&'static str>) {
        for block in self.messages.iter_mut().flat_map(Message::media_blocks_mut) {
            if let ContentBlock::Media {
                handle,
                mime_type,
                alt_text,
            } = block
                && let Some(why) = why(handle)
            {
                *block = crate::message::media_note(mime_type, alt_text.as_deref(), why);
            }
        }
    }
}

/// Why a picture the provider wouldn't take is missing from a request.
pub(crate) const PICTURE_REFUSED: &str = "the provider refused the request with this picture";

#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// A complete content block (tool use, thinking with signature, redacted thinking).
    Block(ContentBlock),
    Usage(Usage),
    Stop(StopReason),
}

/// Why a model refused: its provider's category or code, which it reads as, and the words that came
/// with it.
#[derive(Clone, PartialEq, Eq)]
pub struct Refusal {
    category: String,
    said: Option<Said>,
    asked: Option<String>,
}

// 600: the split of #5653, 2027-01-01, room for a few sentences; a guess, not measured.
const REASON_LIMIT: usize = 600;

impl Refusal {
    /// With the model's own reason, on one line. None leaves it as it is.
    pub fn saying(self, words: &str) -> Self {
        self.with(Said::Model(words.into()))
    }

    /// With `said`, on one line. No words leave it as it is.
    pub fn with(mut self, said: Said) -> Self {
        let said = said.map(|words| {
            let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
            crate::cut::cut(&words, REASON_LIMIT)
        });
        let (Said::Model(words) | Said::Provider(words)) = &said;
        if !words.is_empty() {
            self.said = Some(said);
        }
        self
    }

    /// With every model that was asked and what it answered, when one of them gave its own reason.
    pub fn of_all(mut self, tried: &[TriedModel]) -> Self {
        let asked = || tried.iter().filter(|t| t.was_listed());
        if asked().any(TriedModel::gave_a_reason) {
            let all: Vec<_> = asked().map(TriedModel::describe).collect();
            self.asked = Some(format!("Asked: {}.", all.join("; ")));
        }
        self
    }

    pub fn said(&self) -> Option<&Said> {
        self.said.as_ref()
    }

    /// What [`Self::of_all`] left for whoever is told of the refusal.
    pub fn asked(&self) -> Option<&str> {
        self.asked.as_deref()
    }
}

impl<S: Into<String>> From<S> for Refusal {
    fn from(category: S) -> Self {
        Self {
            category: category.into(),
            said: None,
            asked: None,
        }
    }
}

impl std::ops::Deref for Refusal {
    type Target = str;

    fn deref(&self) -> &str {
        &self.category
    }
}

impl PartialEq<str> for Refusal {
    fn eq(&self, category: &str) -> bool {
        self.category == category
    }
}

impl PartialEq<&str> for Refusal {
    fn eq(&self, category: &&str) -> bool {
        self.category == *category
    }
}

/// Errors are logged this way, and the words are only for those who are told of the refusal.
impl std::fmt::Debug for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.category)?;
        match self.said {
            Some(_) => f.write_str(" with a reason"),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ModelError {
    /// A terminal content decision. The private reason is never part of a public error.
    #[error("the model refused the turn")]
    Refused(Refusal),
    /// Refused, and there is another model that may take the same request over. Each is asked once.
    /// To everyone further out it is [`Self::Refused`].
    #[error("the model refused the turn")]
    RefusedForNow {
        category: String,
        fallback: Box<ModelFallback>,
    },
    #[error("rate limited by the model provider{}", asked_wait(*.retry_after_ms))]
    RateLimited { retry_after_ms: Option<u64> },
    #[error("credits or quota exhausted: {0}")]
    QuotaExhausted(String),
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    /// No connection was established. A turn can retry or fail over, but a live check can
    /// report the connection failure without waiting for a busy provider.
    #[error("provider unavailable: {0}")]
    Unreachable(String),
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    /// The provider refused this request's content as invalid (HTTP 400 or 422): something in
    /// what was sent, such as a stored block it no longer accepts. The turn can repair
    /// the request before retrying. A policy refusal is a separate, terminal error.
    #[error("provider refused the request: {0}")]
    InvalidRequest(String),
    /// The provider does not offer the requested model (unknown, unsupported or retired): no
    /// retry fixes it, but another provider on the lane may offer what this one does not.
    #[error("model not offered by the provider: {0}")]
    UnsupportedModel(String),
    /// The provider refused the credential itself (HTTP 401). Only another credential fixes it, or
    /// another provider on the lane, so a turn waits for one. `provider` is filled in by whoever
    /// knows its name.
    #[error("sign-in refused by the provider: {why}")]
    SignInRefused {
        provider: Option<String>,
        why: String,
    },
    /// The lane's provider has no stored credential, so it was never asked.
    #[error("{why}")]
    SignInMissing { provider: String, why: String },
    #[error("invalid request or response: {0}")]
    Invalid(String),
    #[error("cancelled")]
    Cancelled,
}

fn asked_wait(ms: Option<u64>) -> String {
    ms.filter(|ms| *ms > 0)
        .map(|ms| format!(", which asked for a {} s wait", ms.div_ceil(1000)))
        .unwrap_or_default()
}

impl ModelError {
    /// The provider named a category this build doesn't know. Providers add new ones, and
    /// "it gave none" is a different answer from "it gave one we can't read".
    pub const UNLISTED_REFUSAL: &'static str = "unlisted_category";
    /// The provider said that no category fits. `refusal` alone means that nobody passed one on.
    pub const NO_CATEGORY: &'static str = "no_category";

    /// Whether the next model is asked when one that stands in for a blocked one gives this error. A
    /// sign-in is waited for, and serves the usual model too; a block names who is next itself.
    pub fn passes_over_a_stand_in(&self) -> bool {
        !matches!(
            self,
            Self::Cancelled
                | Self::SignInRefused { .. }
                | Self::SignInMissing { .. }
                | Self::Refused(_)
                | Self::RefusedForNow { .. }
        )
    }

    /// Only recognized category codes can cross from a provider into the private journal.
    pub fn refusal_category(reason: &str) -> Option<&str> {
        matches!(
            reason,
            "refusal"
                | "content_filter"
                | "content_policy_violation"
                | "safety"
                | "policy"
                | "policy_violation"
                | "copyright"
                | "safety_policy"
                | "cyber"
                | "bio"
                | "frontier_llm"
                | "reasoning_extraction"
                | "general_harms"
                | "cryptanalysis"
                | Self::UNLISTED_REFUSAL
                | Self::NO_CATEGORY
        )
        .then_some(reason)
    }

    pub fn refusal(code: &str) -> Option<Self> {
        matches!(
            code,
            "refusal" | "content_filter" | "content_policy_violation"
        )
        .then(|| Self::Refused(code.into()))
    }

    /// Outage-class errors where a deterministic non-LLM fallback beats failing the turn.
    pub fn is_outage(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::QuotaExhausted(_)
                | Self::Unavailable(_)
                | Self::Unreachable(_)
        )
    }

    /// Whether the lane's next provider should be tried: an outage, a refused sign-in, or a model
    /// this provider does not offer.
    pub fn fails_over(&self) -> bool {
        self.is_outage() || matches!(self, Self::UnsupportedModel(_) | Self::SignInRefused { .. })
    }
}

pub type ModelStream = Box<dyn Iterator<Item = Result<ModelEvent, ModelError>> + Send>;

/// Why a model can't be asked yet: its provider's credential can't be read, though it may be soon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotYet {
    pub provider: String,
    pub why: String,
}

pub trait ModelExecutor: Send + Sync {
    /// Set while the model can't be asked yet. A turn that hasn't started waits for it.
    fn not_yet(&self) -> Option<NotYet> {
        None
    }

    /// False while the model is known to be one that can't be asked yet. Reads no credential.
    fn worth_asking(&self) -> bool {
        self.not_yet().is_none()
    }

    /// Whether the turn this model serves has been stopped, so it has nothing to wait for.
    fn stopped(&self) -> bool {
        false
    }

    /// `other`, seen to by whatever sees to this model's calls for its turn. A turn that moves to
    /// another model takes this one, so it can still be counted and stopped.
    fn hand_over(&self, other: Arc<dyn ModelExecutor>) -> Arc<dyn ModelExecutor> {
        other
    }

    /// Tells one model from another. One that only sees to another's calls gives that one's.
    fn identity(&self) -> *const () {
        std::ptr::from_ref(self).cast()
    }

    /// The provider's reported expiry for a cached token. Never sign in, open a vault or
    /// refresh a session to answer this.
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        None
    }

    /// Pictures that can reach the provider, newest messages first. One no provider takes is
    /// left out, as a filtering wrapper leaves out hidden or trimmed ones, so they don't spend
    /// the turn's repair attempts. Those held back for size are in [`Self::held_back_pictures`]
    /// too.
    fn picture_handles(&self, request: &ModelRequest) -> Vec<String> {
        request
            .messages
            .iter()
            .rev()
            .filter(|message| message.removed.is_none())
            .flat_map(Message::sendable_pictures)
            .map(str::to_owned)
            .collect()
    }

    /// The [`Self::picture_handles`] of `request`, just refused, that [`Self::complete`] had left
    /// out to keep it small enough. None of them made the provider refuse it, but one can go out
    /// once another picture is left out.
    fn held_back_pictures(&self, _request: &ModelRequest) -> Vec<String> {
        Vec::new()
    }

    /// The tokens the turn can still add to its latest request before its chat is cut to fit.
    /// `None` before the first request, or when this model doesn't measure them.
    fn room_tokens(&self) -> Option<usize> {
        None
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelResponse {
    pub blocks: Vec<ContentBlock>,
    pub usage: Usage,
    pub stop: StopReason,
}

impl ModelResponse {
    pub fn text(&self) -> String {
        crate::message::text_of(&self.blocks)
    }

    /// The turn as history stores it. Whitespace-only text is dropped (providers reject it), and
    /// a turn left with neither text nor a tool call is stored as [`SILENT_REPLY`], so a silent
    /// turn still replays as valid text.
    pub fn into_message(self) -> Message {
        let mut blocks: Vec<ContentBlock> = self
            .blocks
            .into_iter()
            .filter(|b| !matches!(b, ContentBlock::Text { text, .. } if text.trim().is_empty()))
            .collect();
        if !blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { .. } | ContentBlock::ToolUse { .. }))
        {
            blocks.push(ContentBlock::text(SILENT_REPLY));
        }
        Message::assistant(blocks)
    }
}

/// Folds a stream into one response: adjacent text deltas merge into one text block,
/// and thinking deltas not followed by a signed block are dropped (they are not replayable).
pub fn collect_response(stream: ModelStream) -> Result<ModelResponse, ModelError> {
    collect_response_streaming(stream, |_| {})
}

/// Folds a stream into one response while invoking `on_delta` for assistant `TextDelta` chunks in
/// real time.
///
/// Leading whitespace before the first non-whitespace character is buffered so a whitespace-only
/// response (which may trigger a blank-turn retry) never emits spurious deltas. Once a `ToolUse`
/// block arrives in the same step, any trailing text deltas are still collected into `blocks`
/// without being forwarded to `on_delta`.
pub fn collect_response_streaming(
    stream: ModelStream,
    mut on_delta: impl FnMut(&str),
) -> Result<ModelResponse, ModelError> {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut text = String::new();
    let mut pending_ws = String::new();
    let mut emitted_non_ws = false;
    let mut saw_tool_use = false;
    let mut usage = Usage::default();
    let mut stop = StopReason::EndTurn;
    let flush = |text: &mut String, blocks: &mut Vec<ContentBlock>| {
        if !text.is_empty() {
            blocks.push(ContentBlock::text(std::mem::take(text)));
        }
    };
    for event in stream {
        match event? {
            ModelEvent::TextDelta(t) => {
                if !t.is_empty() {
                    text.push_str(&t);
                    if !saw_tool_use {
                        if emitted_non_ws {
                            on_delta(&t);
                        } else if t.trim().is_empty() {
                            pending_ws.push_str(&t);
                        } else {
                            emitted_non_ws = true;
                            if !pending_ws.is_empty() {
                                let mut combined = std::mem::take(&mut pending_ws);
                                combined.push_str(&t);
                                on_delta(&combined);
                            } else {
                                on_delta(&t);
                            }
                        }
                    }
                }
            }
            ModelEvent::ThinkingDelta(_) => {}
            ModelEvent::Block(b) => {
                if matches!(b, ContentBlock::ToolUse { .. }) {
                    saw_tool_use = true;
                }
                flush(&mut text, &mut blocks);
                blocks.push(b);
            }
            ModelEvent::Usage(u) => usage.add(&u),
            ModelEvent::Stop(s) => {
                if let StopReason::Other(code) = &s
                    && let Some(refusal) = ModelError::refusal(code)
                {
                    return Err(refusal);
                }
                stop = s;
            }
        }
    }
    flush(&mut text, &mut blocks);
    Ok(ModelResponse {
        blocks,
        usage,
        stop,
    })
}

/// Friend trust ladder; `effective = min(friend, transport ceiling)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    Stranger,
    Acquaintance,
    Friend,
    /// The agent's own work, which nobody below Family began. No person has it. It acts as a
    /// Friend does, and reads the agent's private memory, which a [`Trust::is_guest`] turn can't.
    Own,
    Family,
}

impl Trust {
    pub const ALL: [Self; 5] = [
        Self::Stranger,
        Self::Acquaintance,
        Self::Friend,
        Self::Own,
        Self::Family,
    ];

    /// The level's name in files, requests and records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stranger => "stranger",
            Self::Acquaintance => "acquaintance",
            Self::Friend => "friend",
            Self::Own => "own",
            Self::Family => "family",
        }
    }

    /// The level as the least a call needs, in the names a turn's context uses.
    pub fn at_least(self) -> String {
        match self {
            Self::Own => "Own or Family trust".into(),
            Self::Family => "Family trust".into(),
            _ => format!("{self:?} trust or higher"),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == name)
    }

    /// The environment variable a turn's shell passes on whose turn it is in. Ouro on v1 writes and
    /// reads it too (`src/repertoire/mcp-write-guard.ts`). It prevents mistakes and isn't a security
    /// wall: a command can change its own environment.
    pub const SHELL_ENV: &str = "OURO_TURN";

    /// What [`Self::SHELL_ENV`] holds for a command of this turn's, which Ouro stops at `until_ms`
    /// when it has a time limit.
    pub fn for_shell(self, until_ms: Option<u64>) -> String {
        let mut turn = serde_json::json!({"trust": self.as_str()});
        if let Some(until_ms) = until_ms {
            turn["until"] = until_ms.into();
        }
        turn.to_string()
    }

    /// The trust [`Self::for_shell`] passed on. `Err` when `turn` is broken, or its command should
    /// have ended by now: then the trust is a friend's at most.
    pub fn of_shell(turn: &str, now_ms: u64) -> Result<Self, Self> {
        let turn: Value = serde_json::from_str(turn).unwrap_or_default();
        let trust = turn["trust"].as_str().and_then(Self::parse);
        let ended = turn
            .get("until")
            .is_some_and(|until| until.as_u64().is_none_or(|until| until <= now_ms));
        match trust {
            Some(trust) if !ended => Ok(trust),
            trust => Err(trust.unwrap_or(Self::Friend).min(Self::Friend)),
        }
    }

    /// Whether someone below Family began the turn, so it may not read other people's words.
    pub fn is_guest(self) -> bool {
        self < Self::Own
    }
}

/// What a person's turn runs with. Never [`Trust::Own`], whatever a record says.
pub fn effective_trust(friend: Trust, transport_ceiling: Trust) -> Trust {
    match friend.min(transport_ceiling) {
        Trust::Own => Trust::Friend,
        level => level,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolContext {
    pub bundle_id: String,
    pub session_id: String,
    pub trust: Trust,
    /// True only when the turn loop verified a digest-bound approval for exactly this call.
    pub approved: bool,
    pub subagent_depth: u32,
    /// The same for the same call whenever the same message or occurrence is worked on again, on
    /// this machine or another: whoever carries the call out can tell a repeat by it. `None` when
    /// nothing with a key of its own caused the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// For a `shell` call it can also name the job to start (`ouro_hands::jobs::START_AS`).
    pub action_key: Option<String>,
    /// About how many bytes of output this call can add before the chat is cut to fit. `None` when
    /// nobody measured the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_bytes: Option<usize>,
}

impl ToolContext {
    /// The session before a child started or, for a side turn, its chat's.
    pub fn starting_session(&self) -> &str {
        let started = self
            .session_id
            .rsplitn(self.subagent_depth as usize + 1, "/sub-")
            .last()
            .unwrap_or_default();
        started
            .strip_suffix(crate::waiting::BESIDE)
            .unwrap_or(started)
    }

    /// Refuses `tool` to a turn below Friend trust.
    pub fn needs_friend(&self, tool: &str) -> Result<(), String> {
        if self.trust >= Trust::Friend {
            return Ok(());
        }
        let trust = self.trust;
        Err(format!(
            "`{tool}` requires Friend or Family trust; effective trust is {trust:?}"
        ))
    }

    /// Refuses a `tool` to turns below Own trust.
    pub fn needs_own(&self, tool: &str) -> Result<(), String> {
        if !self.trust.is_guest() {
            return Ok(());
        }
        let trust = self.trust;
        Err(format!(
            "`{tool}` needs Own or Family trust; this turn has {trust:?} trust. Fix: {}.",
            self.private_fix()
        ))
    }

    /// What a turn that may not open something private does instead. A Friend's or Acquaintance's
    /// chat can leave it for a Family turn that can. A side turn may have no `family_request`, and a
    /// sub-agent's is refused.
    pub fn private_fix(&self) -> &'static str {
        let beside = self.session_id.ends_with(crate::waiting::BESIDE);
        let known = matches!(self.trust, Trust::Friend | Trust::Acquaintance);
        if known && !beside && self.subagent_depth == 0 {
            "if they want something from there, leave it with `family_request` now: `step` is what to send them, `why` what it's for, `evidence` their exact words. A turn of yours that can open it starts soon and judges it, so leave that to it, and do what the receipt says. For anything else, answer from this chat and its files"
        } else {
            "answer from this chat and its files, or have the owner ask in their own chat"
        }
    }
}

/// A tool's optional field, unless it is empty. Some models fill every field and put `""` or 0 in
/// the ones they don't use, so this is for a field in which neither says anything.
pub fn given<'a>(input: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    use serde_json::Value;
    input.get(key).filter(|v| match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        v => v.as_f64() != Some(0.0),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// The call never ran, as in [`ContentBlock::ToolResult`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_run: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ContentBlock>,
    /// Whose words `content` holds. The turn loop marks those from outside.
    #[serde(default, skip_serializing_if = "Words::is_unsaid")]
    pub words: Words,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            not_run: false,
            media: Vec::new(),
            words: Words::Unsaid,
        }
    }

    pub fn ok_with_media(content: impl Into<String>, media: Vec<ContentBlock>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            not_run: false,
            media,
            words: Words::Unsaid,
        }
    }

    /// What went wrong, in the tool's own words.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            not_run: false,
            media: Vec::new(),
            words: Words::Own,
        }
    }

    /// Why a call never ran.
    pub fn not_run(why: impl Into<String>) -> Self {
        Self {
            not_run: true,
            ..Self::error(why)
        }
    }

    /// Says whose words it holds.
    pub fn with_words(mut self, words: Words) -> Self {
        self.words = words;
        self
    }
}

pub trait ToolExecutor: Send + Sync {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome;

    /// Build descriptions that name other tools only after the list for a turn at `trust` is
    /// filtered.
    fn describe_offered(&self, _tools: &mut [ToolDescriptor], _trust: Trust) {}

    /// Runs a call with the turn's [`CancelToken`], so long-running work can stop when the turn
    /// is cancelled. The turn loop always calls this. Executors with nothing to interrupt keep
    /// the default, which runs [`ToolExecutor::execute`]; wrappers forward it to their members.
    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let _ = cancel;
        self.execute(call, ctx)
    }

    /// Why a tool that [`ToolExecutor::descriptors`] leaves out isn't there, when this executor
    /// knows: the whole answer to a call for it. Wrappers forward it to their members.
    fn why_missing(&self, tool: &str) -> Option<String> {
        let _ = tool;
        None
    }
}

/// The `tools` a turn at `trust` is told of: a guest's never hears of one that would refuse it. A
/// friend still hears of a call that waits for approval, since the owner can approve it.
pub fn offered_tools(tools: &dyn ToolExecutor, trust: Trust) -> Vec<ToolDescriptor> {
    let mut offered = tools.descriptors();
    offered.retain(|d| {
        let refused = (d.refuses_guests && trust.is_guest())
            || d.refuses_strangers(trust)
            || (trust < Trust::Family && d.family_requirement == crate::FamilyRequirement::Always);
        let owner_can_approve =
            trust >= Trust::Friend && d.effect == Effect::Consequential && d.confirm;
        !refused || owner_can_approve
    });
    tools.describe_offered(&mut offered, trust);
    offered
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentSpec {
    pub task: String,
    pub context_slice: Vec<Message>,
    pub allowed_tools: Vec<String>,
    /// The limits its parent chose. `None` is no limit; the harness never fills one in.
    pub max_steps: Option<u32>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub sandbox_profile: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubagentHandle {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Completed,
    Failed,
    BudgetExceeded,
    TimedOut,
    Cancelled,
    BlockedOnApproval,
    /// The child stopped without reporting (its thread died, or its host restarted).
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentResult {
    pub status: SubagentStatus,
    pub summary: String,
    pub artifacts: Vec<String>,
    /// Tool-call ids whose results back the summary; empty means the report is unverified.
    pub evidence_refs: Vec<String>,
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpawnError {
    #[error("capability escalation: parent does not hold tool `{0}`")]
    CapabilityEscalation(String),
    #[error("sub-agent depth limit reached")]
    DepthLimit,
    #[error("unknown sub-agent `{0}`")]
    Unknown(String),
}

/// Where a sub-agent stands. `Finished` is terminal; `Unknown` means the id was never issued
/// by this spawner, so waiting on it would never end.
#[derive(Debug, Clone, PartialEq)]
pub enum SubagentState {
    Running,
    Finished(SubagentResult),
    Unknown,
}

pub trait SubagentSpawner: Send + Sync {
    fn spawn(&self, spec: SubagentSpec, parent: &ToolContext)
    -> Result<SubagentHandle, SpawnError>;
    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult>;
    fn cancel(&self, handle: &SubagentHandle) -> bool;

    /// How often the sub-agent has shown progress ([`CancelToken::beats`]).
    fn beats(&self, _handle: &SubagentHandle) -> u64 {
        0
    }

    /// Whether this process is about to end, and the next one goes on with its sub-agents, so that
    /// a wait for one ends now.
    fn leaving(&self) -> bool {
        false
    }

    /// Whether the process that ran the sub-agent is gone and no other has gone on with it yet. It
    /// still counts as [`SubagentState::Running`].
    fn left(&self, _handle: &SubagentHandle) -> bool {
        false
    }

    /// Where the sub-agent stands. Spawners that track issued ids override this to report
    /// `Unknown`; the default can only tell finished from not finished.
    fn state(&self, handle: &SubagentHandle) -> SubagentState {
        match self.status(handle) {
            Some(result) => SubagentState::Finished(result),
            None => SubagentState::Running,
        }
    }

    /// Blocks until the sub-agent finishes or `timeout` passes, then reports its state, so a
    /// parent waits in one call instead of polling `status`. Returns at once for finished and
    /// unknown ids. The default polls [`SubagentSpawner::state`] with a short backoff.
    fn wait_timeout(&self, handle: &SubagentHandle, timeout: Duration) -> SubagentState {
        let deadline = Instant::now().checked_add(timeout);
        let mut pause = Duration::from_millis(5);
        loop {
            let state = self.state(handle);
            if !matches!(state, SubagentState::Running) {
                return state;
            }
            let left = deadline.map_or(pause, |d| d.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return state;
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod approval_stop_tests {
    use super::*;

    #[test]
    fn an_attempt_left_behind_cannot_stop_the_answer_in_its_place() {
        let stops = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&stops);
        let attempt = CancelToken::for_approval(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        attempt.child().stop_refused_approval().unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        attempt.abandon();
        attempt.child().stop_refused_approval().unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod lets_go_tests {
    use super::*;

    /// Some providers fall silent after their first words, or while they write a call.
    #[test]
    fn a_request_that_hangs_once_begun_stays_only_when_they_have_seen_some_of_it() {
        for (taken, shown) in [(false, false), (true, false), (false, true), (true, true)] {
            let turn = CancelToken::new();
            let request = turn.first_request();
            request.lets_go_after(Duration::ZERO);
            assert!(request.begin());
            if taken {
                request.take();
            }
            assert!(!shown || request.shows());
            assert!(!request.is_cancelled());
            turn.steer_news("the code is 4711", Vec::new());
            assert_eq!(request.is_cancelled(), !shown, "taken: {taken}");
            assert_eq!(request.gave_way(), !shown);
            assert_eq!((request.begin(), request.shows()), (shown, shown));
            assert!(!turn.is_cancelled());
        }
    }

    #[test]
    fn a_request_that_is_done_or_whose_provider_still_sends_stays() {
        let turn = CancelToken::new();
        turn.steer_news("the code is 4711", Vec::new());
        let done = turn.first_request();
        done.done();
        done.lets_go_after(Duration::ZERO);
        let sends = turn.first_request();
        sends.lets_go_after(Duration::from_secs(600));
        sends.heard();
        assert!(!done.is_cancelled() && !sends.is_cancelled());
    }

    /// Asked a second time for its silence, it is as quiet as before.
    #[test]
    fn a_request_is_quiet_until_it_begins_and_from_when_its_provider_last_sent() {
        let turn = CancelToken::new();
        let request = turn.first_request();
        let asked = request.quiet_since().unwrap();
        assert!(request.may_ask_twice());
        assert_eq!(request.quiet_since(), Some(asked));
        while Instant::now() == asked {}
        request.heard();
        assert!(request.quiet_since().unwrap() > asked);
        assert!(request.begin());
        assert_eq!(request.quiet_since(), None);
        let failed = turn.first_request();
        failed.end();
        assert_eq!(failed.quiet_since(), None);
    }

    #[test]
    fn a_word_outlasts_the_hung_request_beside_it_and_can_hang_itself() {
        for word_hangs in [false, true] {
            let turn = CancelToken::new();
            let first = turn.first_request();
            first.lets_go_after(Duration::ZERO);
            let word = turn.word_beside(&first);
            if word_hangs {
                word.lets_go_after(Duration::ZERO);
            }
            assert!(word.begin());
            turn.steer_news("the code is 4711", Vec::new());
            assert!(first.is_cancelled());
            assert_eq!(word.is_cancelled(), word_hangs);
        }
    }

    #[test]
    fn a_change_that_goes_on_alone_is_still_known_for_whose_it_is() {
        let turn = CancelToken::new();
        turn.asked_by(Trust::Friend);
        let message = Arc::new(Answering::new("m1"));
        turn.answers(Arc::clone(&message));
        turn.0.reply.store(7, Ordering::SeqCst);
        let change = turn.for_call(true).for_change();
        assert_eq!(change.is_a_guests(), turn.is_a_guests());
        assert!(change.is_granted() && !change.is_look() && change.reply() == Some(7));
        assert!(Arc::ptr_eq(&change.message().unwrap(), &message));
        turn.cancel();
        assert!(!change.is_cancelled());
    }
}
