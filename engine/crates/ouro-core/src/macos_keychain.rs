//! A macOS keychain save must not open the reset dialog or wait for someone to dismiss it.

use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Same budget as the vault's TOOL_WAIT (Ari's agents, 2026-12-23): a local operation
/// normally answers in under a second. The probe and write share it.
pub const SAVE_WAIT: Duration = Duration::from_secs(30);
pub const NO_DEFAULT: &str = "this macOS account has no default keychain";
pub const MISSING_FILE: &str = "the default keychain file is missing";
pub const CHOOSE_DEFAULT: &str =
    "Choose an existing default keychain in Keychain Access, then retry the save";
pub const UNCONFIRMED: &str = "macOS didn't confirm a usable default keychain";
pub const CHECK_FAILED: &str = "macOS default keychain check failed: ";
pub const TIMED_OUT: &str = "macOS Keychain didn't respond";

/// A tool's exit code (absent if signalled) and output. A keychain read prints its
/// value on stdout, so it is wiped on drop.
pub struct Reply {
    pub code: Option<i32>,
    pub stdout: Zeroizing<Vec<u8>>,
    pub stderr: Vec<u8>,
}

pub enum SaveError {
    Missing(&'static str),
    Unconfirmed,
    Probe(Reply),
    ProbeTool(io::Error),
    Tool(io::Error),
}

/// Only a positive answer authorizes an add. An exit of 1 alone could be a refusal.
pub fn save(
    line: &[u8],
    wait: Duration,
    invoke: impl FnMut(&[&str], Option<&[u8]>, Instant) -> io::Result<Reply>,
) -> Result<Reply, SaveError> {
    save_checking(line, wait, invoke, |path| std::fs::metadata(path))
}

fn save_checking(
    line: &[u8],
    wait: Duration,
    mut invoke: impl FnMut(&[&str], Option<&[u8]>, Instant) -> io::Result<Reply>,
    metadata: impl FnOnce(&Path) -> io::Result<std::fs::Metadata> + Send + 'static,
) -> Result<Reply, SaveError> {
    let deadline = Instant::now() + wait;
    let probe = invoke(&["default-keychain"], None, deadline).map_err(SaveError::ProbeTool)?;
    let detail = String::from_utf8_lossy(&probe.stderr);
    let diagnostic = detail.trim();
    let diagnostic = diagnostic.strip_suffix('.').unwrap_or(diagnostic);
    if probe.code == Some(1)
        && probe.stdout.trim_ascii().is_empty()
        && matches!(
            diagnostic,
            "A default keychain could not be found"
                | "security: SecKeychainCopyDefault: A default keychain could not be found"
                | "security: SecKeychainCopyDomainDefault user: A default keychain could not be found"
        )
    {
        return Err(SaveError::Missing(NO_DEFAULT));
    }
    if probe.code != Some(0) {
        return Err(SaveError::Probe(probe));
    }
    let path = probe.stdout.trim_ascii();
    let path = path
        .strip_prefix(b"\"")
        .and_then(|s| s.strip_suffix(b"\""))
        .unwrap_or(path);
    if !detail.trim().is_empty()
        || path.ends_with(b"/")
        || path.iter().any(|b| b.is_ascii_control() || *b == b'"')
    {
        return Err(SaveError::Unconfirmed);
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(path))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(std::str::from_utf8(path).map_err(|_| SaveError::Unconfirmed)?);
    if !path.is_absolute() {
        return Err(SaveError::Unconfirmed);
    }
    // The default can still name a deleted file. A filesystem lookup can also stall,
    // so only the waiting thread can authorize the add, within the original deadline.
    let path = reserve_lookup(path, deadline).map_err(SaveError::ProbeTool)?;
    let lookup = pipe(move || metadata(&path)).map_err(SaveError::ProbeTool)?;
    match receive(lookup, deadline) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(SaveError::Unconfirmed),
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(SaveError::Missing(MISSING_FILE)),
        Err(e) => return Err(SaveError::ProbeTool(e)),
    }
    if Instant::now() >= deadline {
        return Err(SaveError::ProbeTool(ErrorKind::TimedOut.into()));
    }
    invoke(&["-i"], Some(line), deadline).map_err(SaveError::Tool)
}

fn reserve_lookup(path: PathBuf, deadline: Instant) -> io::Result<Arc<Path>> {
    // 3 lookups: the agent implementing #3688 2026-12-25, so the daemon, vault and A2A
    // can check distinct paths at once; a guess, not a measured workload.
    // A stalled lookup keeps its slot after timeout so retries cannot pile up threads.
    const MAX_LOOKUPS: usize = 3;
    static ACTIVE: Mutex<Vec<Weak<Path>>> = Mutex::new(Vec::new());
    while Instant::now() < deadline {
        {
            let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
            active.retain(|entry| entry.strong_count() != 0);
            if active.len() < MAX_LOOKUPS
                && !active
                    .iter()
                    .any(|entry| entry.upgrade().as_deref() == Some(path.as_path()))
            {
                let path = Arc::<Path>::from(path);
                active.push(Arc::downgrade(&path));
                return Ok(path);
            }
        }
        pause(deadline);
    }
    Err(ErrorKind::TimedOut.into())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[allow(clippy::unwrap_used)]
fn a_stalled_file_check_cannot_multiply_on_retry_or_write_late() {
    use std::fs::{Metadata, metadata};

    fn attempt(
        path: &Path,
        adds: &mut usize,
        lookup: impl FnOnce(&Path) -> io::Result<Metadata> + Send + 'static,
    ) -> Result<Reply, SaveError> {
        // Same one-second budget as the stalled helper tests.
        save_checking(
            b"",
            Duration::from_secs(1),
            |args, _, _| {
                if args == ["-i"] {
                    *adds += 1;
                }
                Ok(Reply {
                    code: Some(0),
                    stdout: Zeroizing::new(path.as_os_str().as_encoded_bytes().to_vec()),
                    stderr: Vec::new(),
                })
            },
            lookup,
        )
    }

    let held = tempfile::NamedTempFile::new().unwrap();
    let other = tempfile::NamedTempFile::new().unwrap();
    let (release, wait) = mpsc::channel();
    let (finished, exited) = mpsc::channel();
    let mut adds = 0;
    let first = attempt(held.path(), &mut adds, move |path| {
        wait.recv_timeout(SAVE_WAIT).map_err(io::Error::other)?;
        let result = metadata(path);
        finished.send(()).map_err(io::Error::other)?;
        result
    });
    let (started, retries) = mpsc::channel();
    let retry = attempt(held.path(), &mut adds, move |p| {
        started.send(()).unwrap();
        metadata(p)
    });
    let mut other_adds = 0;
    let independent = attempt(other.path(), &mut other_adds, |p| metadata(p));
    release.send(()).unwrap();
    exited.recv_timeout(SAVE_WAIT).unwrap();
    for result in [first, retry] {
        assert!(matches!(result, Err(SaveError::ProbeTool(e)) if e.kind() == ErrorKind::TimedOut));
    }
    assert_eq!(retries.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert!(independent.is_ok());
    assert_eq!(other_adds, 1);
    assert_eq!(adds, 0);
    assert!(attempt(held.path(), &mut adds, |p| metadata(p)).is_ok());
    assert_eq!(adds, 1);
}

pub fn save_with_command(
    security: impl Fn() -> Command,
    line: &[u8],
    wait: Duration,
) -> Result<Reply, SaveError> {
    save(line, wait, |args, input, end| {
        let mut tool = security();
        tool.args(args);
        run(tool, input, end)
    })
}

/// Keep the child handle on the waiting thread. A stalled input pipe must not prevent
/// killing the child, and a failed write must not turn a zero exit into a successful save.
pub fn run(mut cmd: Command, input: Option<&[u8]>, deadline: Instant) -> io::Result<Reply> {
    if Instant::now() >= deadline {
        return Err(ErrorKind::TimedOut.into());
    }
    crate::hooks::own_process_group(&mut cmd);
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = communicate(&mut child, input, deadline);
    if result.is_err() {
        // The group leader is still unreaped here: its PID cannot have been recycled.
        // Stop just the group created above, including children holding inherited pipes.
        #[cfg(unix)]
        crate::hooks::kill_group(child.id());
        let killed = child.kill();
        // Match the one-second reap allowance in ouro_cli::output_fed_until. A kernel
        // that cannot stop the child promptly must not block the caller's thread.
        let until = Instant::now() + Duration::from_secs(1);
        while child.try_wait()?.is_none() {
            if Instant::now() >= until {
                std::thread::Builder::new().spawn(move || child.wait())?;
                return Err(io::Error::other(
                    "couldn't confirm the keychain tool exited",
                ));
            }
            pause(until);
        }
        killed?;
    }
    let (reply, written) = result?;
    if reply.code == Some(0) {
        written?;
    }
    Ok(reply)
}

fn pipe<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<Receiver<io::Result<T>>> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(work());
    })?;
    Ok(rx)
}

fn receive<T>(rx: Receiver<io::Result<T>>, deadline: Instant) -> io::Result<T> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => ErrorKind::TimedOut,
            RecvTimeoutError::Disconnected => ErrorKind::BrokenPipe,
        })?
}

fn read(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn pause(deadline: Instant) {
    // Match ouro_cli::output_fed_until's wait granularity.
    std::thread::sleep(
        Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
    );
}

fn communicate(
    child: &mut Child,
    input: Option<&[u8]>,
    deadline: Instant,
) -> io::Result<(Reply, io::Result<()>)> {
    let stdout = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
    let stderr = child.stderr.take().ok_or(ErrorKind::BrokenPipe)?;
    let out = pipe(move || read(stdout))?;
    let err = pipe(move || read(stderr))?;
    let written = if let Some(input) = input {
        let mut stdin = child.stdin.take().ok_or(ErrorKind::BrokenPipe)?;
        let bytes = Zeroizing::new(input.to_vec());
        let writer = pipe(move || stdin.write_all(&bytes))?;
        receive(writer, deadline)
    } else {
        Ok(())
    };
    // Do not reap the leader while a descendant can still have one of the pipes open. An unrelated
    // process can hold one too (see `exec::Started`). The deadline is enough for that here:
    // saves are rare, and one that timed out says so and can be made again.
    let stdout = Zeroizing::new(receive(out, deadline)?);
    let stderr = receive(err, deadline)?;
    let status = loop {
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        pause(deadline);
    };
    // A tool that refused the add can close stdin early. Keep its status when available.
    Ok((
        Reply {
            code: status.code(),
            stdout,
            stderr,
        },
        written,
    ))
}
