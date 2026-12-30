//! Lower-layer execution callbacks. Layers above implement these; layers below consume them,
//! so no crate imports upward.

use crate::message::{ContentBlock, Effect, Message, SILENT_REPLY, ToolDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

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
    /// The program's exit status and all it wrote, read as [`Started`] reads it. Standard input
    /// is empty.
    fn output_once_ended(&mut self) -> std::io::Result<std::process::Output> {
        self.output_fed_once_ended(None)
    }

    /// [`Self::output_once_ended`], with `input` on its standard input (wiped once written).
    fn output_fed_once_ended(
        &mut self,
        input: Option<Zeroizing<Vec<u8>>>,
    ) -> std::io::Result<std::process::Output>;
}

impl OutputOnceEnded for std::process::Command {
    fn output_fed_once_ended(
        &mut self,
        input: Option<Zeroizing<Vec<u8>>>,
    ) -> std::io::Result<std::process::Output> {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let ended = Started::new(self, input)?.finish(&mut stdout, &mut stderr, &|| false)?;
        Ok(std::process::Output {
            status: ended.status,
            stdout,
            stderr,
        })
    }
}

/// A running program whose output is read until the program ends, not until its output closes:
/// macOS can't make a pipe that new processes never inherit, so an unrelated process started at
/// that moment can hold it open for as long as it lives. What something the program left running
/// writes later is not read. Windows has no such gap, so there it is read until it closes.
pub struct Started {
    child: std::process::Child,
    out: Stream,
    err: Stream,
}

/// How a [`Started`] program ended.
pub struct Ended {
    pub status: std::process::ExitStatus,
    /// Whether another process still had the program's output open.
    pub held: bool,
}

impl Started {
    /// Starts `cmd` with `input` on its standard input (wiped once written), or with none.
    pub fn new(
        cmd: &mut std::process::Command,
        input: Option<Zeroizing<Vec<u8>>>,
    ) -> std::io::Result<Self> {
        use std::process::Stdio;
        let mut child = cmd
            .stdin(match input {
                Some(_) => Stdio::piped(),
                None => Stdio::null(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
            // A program that exits without reading gets a broken pipe here; its status says why.
            std::thread::spawn(move || {
                let _ = std::io::Write::write_all(&mut pipe, &input);
            });
        }
        let streams = Stream::new(child.stdout.take())
            .and_then(|out| Ok((out, Stream::new(child.stderr.take())?)));
        match streams {
            Ok((out, err)) => Ok(Self { child, out, err }),
            Err(e) => {
                crate::hooks::stop_process_group(&mut child);
                Err(e)
            }
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Hands what the program writes to `out` and `err` until it ends. Stops it, and its process
    /// group if it has its own, when either can't take more or once `stop` says so (`TimedOut`).
    pub fn finish(
        mut self,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
        stop: &dyn Fn() -> bool,
    ) -> std::io::Result<Ended> {
        let ended = self.read(out, err, stop);
        if ended.is_err() {
            crate::hooks::kill_group(self.child.id());
            let _ = self.child.kill();
            // The second `ouro_cli::output_fed_until` has long given it: a kernel that can't stop
            // it at once must not hold the caller.
            let by = Instant::now() + Duration::from_secs(1);
            while matches!(self.child.try_wait(), Ok(None)) {
                if Instant::now() >= by {
                    std::thread::spawn(move || self.child.wait());
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        ended
    }

    fn read(
        &mut self,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
        stop: &dyn Fn() -> bool,
    ) -> std::io::Result<Ended> {
        let mut pause = Duration::from_millis(1);
        loop {
            // Looked at before reading, so all the program wrote is there to read.
            if let Some(status) = self.child.try_wait()? {
                let out_held = self.out.rest(out, stop)?;
                let err_held = self.err.rest(err, stop)?;
                return Ok(Ended {
                    status,
                    held: out_held || err_held,
                });
            }
            if stop() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            if self.out.some(out)? + self.err.some(err)? > 0 {
                pause = Duration::from_millis(1);
                continue;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }
}

/// One of a program's outputs. Reading it never waits. `None` once it closed.
#[cfg(unix)]
struct Stream(Option<Box<dyn Pipe>>);

#[cfg(unix)]
trait Pipe: std::io::Read + std::os::fd::AsFd + Send {}

#[cfg(unix)]
impl<T: std::io::Read + std::os::fd::AsFd + Send> Pipe for T {}

#[cfg(unix)]
impl Stream {
    fn new(pipe: Option<impl Pipe + 'static>) -> std::io::Result<Self> {
        if let Some(pipe) = &pipe {
            rustix::io::ioctl_fionbio(pipe, true)?;
        }
        Ok(Self(pipe.map(|pipe| Box::new(pipe) as _)))
    }

    /// Hands on some of what waits here, and says how much.
    fn some(&mut self, to: &mut dyn std::io::Write) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        let mut buf = [0; 16 * 1024];
        let Some(pipe) = &mut self.0 else {
            return Ok(0);
        };
        match pipe.read(&mut buf) {
            Ok(0) => self.0 = None,
            Ok(n) => return to.write_all(&buf[..n]).map(|()| n),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
        Ok(0)
    }

    /// Hands on what an ended program left here, and says whether another process has it open.
    fn rest(
        &mut self,
        to: &mut dyn std::io::Write,
        _stop: &dyn Fn() -> bool,
    ) -> std::io::Result<bool> {
        let Some(pipe) = &mut self.0 else {
            return Ok(false);
        };
        // No more than waits now: a process that holds it open could go on writing for ever.
        let left = rustix::io::ioctl_fionread(&*pipe)?;
        std::io::copy(&mut std::io::Read::take(&mut *pipe, left), to)?;
        Ok(!matches!(pipe.read(&mut [0]), Ok(0)))
    }
}

/// One of a program's outputs, read on its own thread. `None` once it closed.
#[cfg(not(unix))]
struct Stream(Option<std::sync::mpsc::Receiver<Vec<u8>>>);

#[cfg(not(unix))]
impl Stream {
    fn new(pipe: Option<impl std::io::Read + Send + 'static>) -> std::io::Result<Self> {
        Ok(Self(pipe.map(|mut pipe| {
            // A few chunks, so a program that writes faster than its reader waits for it.
            let (tx, rx) = std::sync::mpsc::sync_channel(4);
            std::thread::spawn(move || {
                let mut buf = [0; 16 * 1024];
                while let Ok(n @ 1..) = pipe.read(&mut buf) {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
            });
            rx
        })))
    }

    /// Hands on some of what waits here, and says how much.
    fn some(&mut self, to: &mut dyn std::io::Write) -> std::io::Result<usize> {
        use std::sync::mpsc::TryRecvError;
        match self.0.as_ref().map(std::sync::mpsc::Receiver::try_recv) {
            Some(Ok(chunk)) => return to.write_all(&chunk).map(|()| chunk.len()),
            Some(Err(TryRecvError::Disconnected)) => self.0 = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        Ok(0)
    }

    /// Hands on the rest until it closes, so no other process has it open then.
    fn rest(
        &mut self,
        to: &mut dyn std::io::Write,
        stop: &dyn Fn() -> bool,
    ) -> std::io::Result<bool> {
        while self.0.is_some() {
            if self.some(to)? == 0 {
                if stop() {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(false)
    }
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
    fn a_program_is_fed_and_says_who_holds_its_output() {
        use super::{OutputOnceEnded, Started};
        let sh = |script: &str| {
            let mut sh = std::process::Command::new("/bin/sh");
            sh.args(["-c", script]);
            sh
        };
        let fed = sh("cat; echo done").output_fed_once_ended(Some(b"in,".to_vec().into()));
        assert_eq!(fed.unwrap().stdout, b"in,done\n");
        // Scripts write to these by name, which Linux refuses when they are sockets.
        let named = sh("echo a > /dev/stdout; echo b > /dev/stderr").output_once_ended();
        let named = named.unwrap();
        assert_eq!((&*named.stdout, &*named.stderr), (&b"a\n"[..], &b"b\n"[..]));

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let started = Started::new(&mut sh("sleep 30 & echo hi"), None).unwrap();
        let ended = started.finish(&mut out, &mut err, &|| false).unwrap();
        assert_eq!((ended.held, &*out), (true, &b"hi\n"[..]));
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_program_is_stopped_when_asked_and_when_its_output_has_nowhere_to_go() {
        use super::Started;
        let began = std::time::Instant::now();
        let mut long = std::process::Command::new("/bin/sleep");
        let mut void = std::io::sink();
        let stopped = (Started::new(long.arg("30"), None).unwrap())
            .finish(&mut void, &mut std::io::sink(), &|| true)
            .err();
        assert_eq!(stopped.unwrap().kind(), std::io::ErrorKind::TimedOut);
        let mut endless = std::process::Command::new("/usr/bin/yes");
        // A slice takes no more than its length.
        let full = (Started::new(&mut endless, None).unwrap())
            .finish(&mut &mut [0; 10][..], &mut void, &|| false)
            .err();
        assert_eq!(full.unwrap().kind(), std::io::ErrorKind::WriteZero);
        assert!(began.elapsed() < std::time::Duration::from_secs(20));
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
            std::fs::write(&tool, "#!/bin/sh\necho \"$1 $KEPT ${GONE-gone} $PWD\"\n").unwrap();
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

/// One piece of guidance for a running turn.
#[derive(Debug)]
struct Guidance {
    text: String,
    note_id: Option<String>,
    /// The pictures that go with the words.
    pictures: Vec<ContentBlock>,
    /// When the person the turn answers sent it. `None` when it is no message of theirs.
    sent_ms: Option<u64>,
    /// Whether it should change what the turn is about to do.
    urgent: bool,
}

#[derive(Debug, Default)]
struct Steering {
    queued: Vec<Guidance>,
    read: Vec<String>,
}

impl Steering {
    fn knows(&self, id: &str) -> bool {
        self.read.iter().any(|seen| seen == id)
            || self
                .queued
                .iter()
                .any(|piece| piece.note_id.as_deref() == Some(id))
    }

    fn take(&mut self, count: usize) -> impl Iterator<Item = (String, Vec<ContentBlock>)> + '_ {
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

#[derive(Debug, Default)]
struct TurnSignals {
    cancelled: AtomicBool,
    abandoned: AtomicBool,
    approval_stop: Option<ApprovalStop>,
    steering: Mutex<Steering>,
    beats: AtomicU64,
    beat_at: BeatAt,
    /// Each tool call under way that can say nothing for long.
    limits: Mutex<Vec<Limit>>,
    /// What else the turn has open, by number, for as long as that takes.
    open: Mutex<Vec<(u64, Alive)>>,
    opened: AtomicU64,
    waiting: AtomicU64,
    parent: Option<Arc<TurnSignals>>,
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

    fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        let mut cur = self.parent.as_deref();
        while let Some(parent) = cur {
            if parent.cancelled.load(Ordering::SeqCst) {
                return true;
            }
            cur = parent.parent.as_deref();
        }
        false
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
    #[cfg(windows)] Option<Arc<ForegroundScope>>,
);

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
            #[cfg(windows)]
            None,
        )
    }

    pub(crate) fn stop_refused_approval(&self) -> Result<(), String> {
        if let Some(ApprovalStop(record)) = &self.0.root().approval_stop {
            record()?;
        }
        Ok(())
    }

    /// A child can lose ownership independently, but still reads the same mailbox.
    pub fn shares_mailbox(&self, other: &Self) -> bool {
        std::ptr::eq(self.0.root(), other.0.root())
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
            #[cfg(windows)]
            self.1.clone(),
        )
    }

    #[cfg(windows)]
    pub fn with_foreground_scope(mut self, scope: ForegroundScope) -> Self {
        self.1 = Some(Arc::new(scope));
        self
    }

    #[cfg(windows)]
    pub fn foreground_scope(&self) -> Option<&ForegroundScope> {
        self.1.as_deref()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// Cancels the turn for good: another attempt has taken its place, so whatever of it comes
    /// back to life saves, sends and tells nothing.
    pub fn abandon(&self) {
        self.0.root().abandoned.store(true, Ordering::SeqCst);
        self.0.root().cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_abandoned(&self) -> bool {
        self.0.root().abandoned.load(Ordering::SeqCst)
    }

    /// Marks progress: the turn loop beats as each tool call starts and ends, and whatever sees
    /// a long call get on (a shell's output, a sub-agent's steps, the model's stream) beats too.
    pub fn beat(&self) {
        self.0.root().beat();
    }

    /// How many times the turn has beaten. A count that stands still is a turn that does too.
    pub fn beats(&self) -> u64 {
        self.0.root().beats.load(Ordering::SeqCst)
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
        });
        Within(self.clone(), call)
    }

    /// Says that `what` is alive in the turn, however long it says nothing, until the returned
    /// value is dropped. For what something else ends, such as a request with its own timeout.
    pub fn alive_while(&self, what: Alive) -> AliveWhile {
        let root = self.0.root();
        let id = root.opened.fetch_add(1, Ordering::SeqCst);
        lock_open(root).push((id, what));
        AliveWhile(self.clone(), id)
    }

    /// What is alive in the turn now. A call past the limit it named no longer is.
    pub fn alive_inside(&self) -> Alive {
        let root = self.0.root();
        let limits = lock_limits(root);
        let call = limits.iter().rev().find(|l| l.began.elapsed() < l.limit);
        if let Some(call) = call {
            return call.what;
        }
        if let Some((_, what)) = lock_open(root).last() {
            return *what;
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
        let at = &self.0.root().beat_at.0;
        let beat_at = *at.lock().unwrap_or_else(PoisonError::into_inner);
        beat_at.elapsed().saturating_sub(limit)
    }

    /// Queues guidance for the running turn. Blank text is ignored.
    pub fn steer(&self, text: impl Into<String>) {
        self.steer_with(text, Vec::new());
    }

    /// [`Self::steer`], with the pictures the words describe.
    pub fn steer_with(&self, text: impl Into<String>, pictures: Vec<ContentBlock>) {
        self.queue(text.into(), pictures, true, None, None);
    }

    /// [`Self::steer_with`], for a message the person the turn answers sent at `sent_ms`.
    pub fn steer_said(&self, text: impl Into<String>, pictures: Vec<ContentBlock>, sent_ms: u64) {
        self.queue(text.into(), pictures, true, None, Some(sent_ms));
    }

    /// Queues a note, which skips the calls that haven't started only when `urgent`. False when
    /// the pending-file reader or another push already took this ID.
    pub fn steer_note(&self, text: &str, id: Option<&str>, urgent: bool) -> bool {
        self.queue(text.into(), Vec::new(), urgent, id.map(str::to_owned), None)
    }

    /// Queues words for the turn to read with its next step, skipping and interrupting nothing.
    pub fn note(&self, text: impl Into<String>) {
        self.queue(text.into(), Vec::new(), false, None, None);
    }

    fn queue(
        &self,
        text: String,
        pictures: Vec<ContentBlock>,
        urgent: bool,
        note_id: Option<String>,
        sent_ms: Option<u64>,
    ) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        let mut steering = self.steering();
        if note_id.as_deref().is_some_and(|id| steering.knows(id)) {
            return false;
        }
        steering.queued.push(Guidance {
            text,
            note_id,
            pictures,
            sent_ms,
            urgent,
        });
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
    pub(crate) fn preview_guidance(&self) -> (usize, usize, Vec<ContentBlock>) {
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
        let Steering { queued: left, read } = std::mem::take(&mut *self.steering());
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

fn lock_open(root: &TurnSignals) -> MutexGuard<'_, Vec<(u64, Alive)>> {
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
        root.touch();
        lock_open(root).retain(|(id, _)| *id != self.1);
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

/// Settable clock for deterministic tests (no wall-clock sleeps).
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
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }
}

/// Default output token ceiling for modern reasoning/tool-using models.
/// Provider adapters clamp this safely to each model's catalog `max_output_tokens`.
pub const DEFAULT_MAX_TOKENS: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    /// Output hit the token limit; callers continue or surface truncation, never crash.
    MaxTokens,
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
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

impl ModelRequest {
    pub fn new(lane: &str, model: &str, messages: Vec<Message>) -> Self {
        Self {
            lane: lane.into(),
            model: model.into(),
            system: Vec::new(),
            messages,
            tools: Vec::new(),
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: None,
            effort: None,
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
            messages: crate::message::sendable_messages(&self.messages),
            lane: self.lane.clone(),
            model: self.model.clone(),
            tools: self.tools.clone(),
            max_tokens: self.max_tokens,
            thinking: self.thinking.clone(),
            effort: self.effort,
        }
    }

    /// This request with what providers most often refuse taken out, sent once when one refuses
    /// the request itself ([`ModelError::InvalidRequest`]): no thinking blocks and no thinking
    /// asked for (a signature from another model or provider, or a tool call it expected
    /// thinking before), and each image or file as a short note instead.
    pub fn repaired(&self) -> ModelRequest {
        let messages = self
            .messages
            .iter()
            .map(|m| Message {
                content: m.content.iter().filter_map(repaired_block).collect(),
                ..m.clone()
            })
            .collect();
        ModelRequest {
            messages,
            thinking: None,
            ..self.clone()
        }
    }
}

fn repaired_block(block: &ContentBlock) -> Option<ContentBlock> {
    match block {
        b if b.is_thinking() => None,
        ContentBlock::Media {
            mime_type,
            alt_text,
            ..
        } => Some(crate::message::media_note(
            mime_type,
            alt_text.as_deref(),
            "the request was refused with it; this model may not take pictures",
        )),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            media,
            ..
        } => Some(ContentBlock::tool_result_with_media(
            tool_use_id,
            content,
            *is_error,
            media.iter().filter_map(repaired_block).collect(),
        )),
        other => Some(other.clone()),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// A complete content block (tool use, thinking with signature, redacted thinking).
    Block(ContentBlock),
    Usage(Usage),
    Stop(StopReason),
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ModelError {
    /// A terminal content decision. The private reason is never part of a public error.
    #[error("the model refused the turn")]
    Refused(String),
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
    /// what was sent, such as a stored block it no longer accepts. Sending the same request
    /// again fails the same way; [`ModelRequest::repaired`] is what to send once instead.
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
        )
        .then_some(reason)
    }

    pub fn refusal(code: &str) -> Option<Self> {
        matches!(
            code,
            "refusal" | "content_filter" | "content_policy_violation"
        )
        .then(|| Self::Refused(code.to_string()))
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

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == name)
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
    pub action_key: Option<String>,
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

    /// Refuses to a guest's turn a `tool` that can answer with other people's words or the
    /// agent's private notes.
    pub fn needs_own(&self, tool: &str) -> Result<(), String> {
        if !self.trust.is_guest() {
            return Ok(());
        }
        Err(format!(
            "`{tool}` can show other people's messages or your private notes, so a guest's turn can't use it. Fix: answer from this chat and its files, or have the owner ask in their own chat."
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ContentBlock>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            media: Vec::new(),
        }
    }

    pub fn ok_with_media(content: impl Into<String>, media: Vec<ContentBlock>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            media,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            media: Vec::new(),
        }
    }
}

pub trait ToolExecutor: Send + Sync {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome;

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
        let owner_can_approve =
            trust >= Trust::Friend && d.effect == Effect::Consequential && d.confirm;
        !d.refuses_guests || !trust.is_guest() || owner_can_approve
    });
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
