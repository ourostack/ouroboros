//! Bounded macOS keychain reads and saves, without repeated unattended unlock requests.

use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Reads share the vault's existing 30-second budget, including the lock check.
pub const READ_WAIT: Duration = SAVE_WAIT;
pub const UNLOCK: &str =
    "Unlock it in Keychain Access or run `security unlock-keychain`, then retry";
pub const LOCKED: &str = "macOS Keychain is locked";
pub const LOCK_UNKNOWN: &str = "macOS Keychain's lock status could not be checked";
pub const READ_TIMED_OUT: &str =
    "macOS Keychain didn't respond; it may be locked or waiting for approval";
pub const DIALOG: &str =
    "If macOS still shows its password dialog, entering its password unlocks it; Cancel closes it";

// Security's status query opens no dialog. `security show-keychain-info` reports settings,
// not the lock bit (verified by the disposable-keychain work for #5226).
const LOCK_STATUS_SCRIPT: &str = r#"ObjC.import("Security")
const keychain = Ref(), status = Ref()
const asked = $.SecKeychainCopyDefault(keychain) === 0 && $.SecKeychainGetStatus(keychain[0], status) === 0
asked ? (status[0] & 1 ? "open" : "locked") : "unknown""#;

#[derive(Default)]
struct ReadGate {
    requested: AtomicBool,
}

impl ReadGate {
    fn read(
        &self,
        args: &[&str],
        deadline: Instant,
        mut invoke: impl FnMut(&str, &[&str], Instant) -> io::Result<Reply>,
    ) -> io::Result<Reply> {
        let probe = invoke(
            "/usr/bin/osascript",
            &["-l", "JavaScript", "-e", LOCK_STATUS_SCRIPT],
            deadline,
        )
        .map_err(|e| io::Error::new(e.kind(), format!("{LOCK_UNKNOWN}: {e}. {UNLOCK}")))?;
        let locked = match (probe.code, probe.stdout.trim_ascii()) {
            (Some(0), b"open") => false,
            (Some(0), b"locked") => true,
            _ => return Err(io::Error::other(format!("{LOCK_UNKNOWN}. {UNLOCK}"))),
        };
        if locked && self.requested.swap(true, Ordering::SeqCst) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("{LOCKED}; this process already asked to unlock it. {UNLOCK}. {DIALOG}"),
            ));
        }
        let out = invoke("/usr/bin/security", args, deadline).map_err(|e| {
            self.requested.store(true, Ordering::SeqCst);
            if e.kind() == ErrorKind::TimedOut {
                let why = if locked { LOCKED } else { READ_TIMED_OUT };
                io::Error::new(
                    e.kind(),
                    format!("{why}; the read timed out. {UNLOCK}. {DIALOG}"),
                )
            } else {
                io::Error::new(
                    e.kind(),
                    format!("macOS Keychain read failed: {e}. {UNLOCK}"),
                )
            }
        })?;
        // A missing item does not establish that the keychain was unlocked. Only a
        // successful read re-arms a locked episode; retries after Cancel/wrong password don't.
        if out.code == Some(0) {
            self.requested.store(false, Ordering::SeqCst);
        }
        match out.code {
            Some(128) => {
                self.requested.store(true, Ordering::SeqCst);
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("The macOS Keychain prompt was cancelled or denied. {UNLOCK}"),
                ))
            }
            Some(51) => {
                self.requested.store(true, Ordering::SeqCst);
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "macOS Keychain refused access; the password may be wrong or the item may deny access. {UNLOCK}; if already open, check the item's Access Control"
                    ),
                ))
            }
            Some(36) => Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "{LOCKED}, or this session cannot ask for access. {UNLOCK} in the Mac's logged-in session"
                ),
            )),
            _ => Ok(out),
        }
    }
}

/// One unlock opportunity per process while the default keychain stays locked. macOS owns
/// its dialog: killing `security` cannot dismiss it. An unknown lock state fails closed.
pub fn read_secret(args: &[&str], deadline: Instant) -> io::Result<Reply> {
    static GATE: ReadGate = ReadGate {
        requested: AtomicBool::new(false),
    };
    GATE.read(args, deadline, |program, args, end| {
        let mut command = Command::new(program);
        command.args(args);
        run(command, None, end)
    })
}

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
    // Do not reap the leader while a descendant can still have one of the pipes open.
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod locked_reads {
    use super::*;

    const FIND: &[&str] = &[
        "find-generic-password",
        "-s",
        "ouro.test",
        "-a",
        "synthetic",
        "-w",
    ];

    fn reply(code: i32, stdout: &[u8]) -> Reply {
        Reply {
            code: Some(code),
            stdout: Zeroizing::new(stdout.to_vec()),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn one_unlock_request_survives_timeout_cancel_wrong_password_and_missing_item() {
        for outcome in [None, Some(128), Some(51), Some(44), Some(36)] {
            let gate = ReadGate::default();
            let deadline = Instant::now() + READ_WAIT;
            let mut finds = 0;
            let mut invoke = |program: &str, args: &[&str], end| {
                assert_eq!(end, deadline, "probe and read share one deadline");
                if program == "/usr/bin/osascript" {
                    assert_eq!(args, ["-l", "JavaScript", "-e", LOCK_STATUS_SCRIPT]);
                    return Ok(reply(0, b"locked\n"));
                }
                assert_eq!(program, "/usr/bin/security");
                assert_eq!(args, FIND);
                finds += 1;
                match outcome {
                    Some(code) => Ok(reply(code, b"")),
                    None => Err(ErrorKind::TimedOut.into()),
                }
            };
            let first = gate.read(FIND, deadline, &mut invoke);
            if outcome == Some(44) {
                assert_eq!(first.unwrap().code, Some(44));
            } else {
                let error = first.err().unwrap();
                assert!(error.to_string().contains(UNLOCK), "{error}");
                if outcome.is_none() {
                    assert_eq!(error.kind(), ErrorKind::TimedOut);
                    assert!(error.to_string().contains(LOCKED));
                    assert!(error.to_string().contains(DIALOG));
                }
            }
            for _ in 0..2 {
                let error = gate.read(FIND, deadline, &mut invoke).err().unwrap();
                assert_eq!(error.kind(), ErrorKind::PermissionDenied);
                assert!(error.to_string().contains("already asked"));
                assert!(error.to_string().contains(UNLOCK));
            }
            assert_eq!(finds, 1);
        }
    }

    #[test]
    fn unlocking_recovers_the_same_secret_and_allows_a_later_unlock_request() {
        let gate = ReadGate::default();
        let mut finds = 0;
        for locked in [true, false, true] {
            let out = gate.read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                if program == "/usr/bin/osascript" {
                    return Ok(reply(0, if locked { b"locked" } else { b"open" }));
                }
                finds += 1;
                if locked {
                    Err(ErrorKind::TimedOut.into())
                } else {
                    Ok(reply(0, b"synthetic-value\n"))
                }
            });
            if locked {
                assert_eq!(out.err().unwrap().kind(), ErrorKind::TimedOut);
            } else {
                assert_eq!(out.unwrap().stdout.as_slice(), b"synthetic-value\n");
            }
        }
        assert_eq!(finds, 3);
    }

    #[test]
    fn an_unknown_or_failed_probe_cannot_prompt_or_rearm_a_refused_read() {
        let gate = ReadGate {
            requested: AtomicBool::new(true),
        };
        for output in ["unknown", "", "unexpected"] {
            let error = gate
                .read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                    assert_eq!(program, "/usr/bin/osascript");
                    Ok(reply(0, output.as_bytes()))
                })
                .err()
                .unwrap();
            assert!(error.to_string().contains(LOCK_UNKNOWN));
            assert!(error.to_string().contains(UNLOCK));
            assert!(gate.requested.load(Ordering::SeqCst));
        }
        for kind in [ErrorKind::TimedOut, ErrorKind::NotFound] {
            let error = gate
                .read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                    assert_eq!(program, "/usr/bin/osascript");
                    Err(kind.into())
                })
                .err()
                .unwrap();
            assert_eq!(error.kind(), kind);
            assert!(error.to_string().contains(LOCK_UNKNOWN));
            assert!(gate.requested.load(Ordering::SeqCst));
        }
        let error = gate
            .read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                assert_eq!(program, "/usr/bin/osascript");
                Ok(reply(1, b"open"))
            })
            .err()
            .unwrap();
        assert!(error.to_string().contains(LOCK_UNKNOWN));
    }

    #[test]
    fn concurrent_locked_reads_reserve_only_one_unlock_opportunity() {
        let gate = Arc::new(ReadGate::default());
        let (started, waiting) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let other = gate.clone();
        let first = std::thread::spawn(move || {
            other.read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                if program == "/usr/bin/osascript" {
                    return Ok(reply(0, b"locked"));
                }
                started.send(()).unwrap();
                proceed.recv_timeout(READ_WAIT).unwrap();
                Err(ErrorKind::TimedOut.into())
            })
        });
        waiting.recv_timeout(READ_WAIT).unwrap();
        let retry = gate.read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
            assert_eq!(program, "/usr/bin/osascript");
            Ok(reply(0, b"locked"))
        });
        release.send(()).unwrap();
        assert!(retry.err().unwrap().to_string().contains("already asked"));
        assert_eq!(
            first.join().unwrap().err().unwrap().kind(),
            ErrorKind::TimedOut
        );
    }

    #[test]
    fn open_reads_preserve_missing_status_and_do_not_hide_tool_errors() {
        for code in [0, 44, 50] {
            let out = ReadGate::default()
                .read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                    Ok(if program == "/usr/bin/osascript" {
                        reply(0, b"open")
                    } else {
                        reply(code, b"synthetic-value")
                    })
                })
                .unwrap();
            assert_eq!(out.code, Some(code));
        }
        let error = ReadGate::default()
            .read(FIND, Instant::now() + READ_WAIT, |program, _, _| {
                if program == "/usr/bin/osascript" {
                    Ok(reply(0, b"open"))
                } else {
                    Err(ErrorKind::NotFound.into())
                }
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert!(error.to_string().contains("read failed"));
    }

    #[test]
    fn a_real_stalled_read_is_killed_within_the_shared_deadline() {
        let gate = ReadGate::default();
        let start = Instant::now();
        // Same one-second budget as the existing stalled-helper regressions.
        let deadline = start + Duration::from_secs(1);
        let error = gate
            .read(FIND, deadline, |program, _, end| {
                if program == "/usr/bin/osascript" {
                    return Ok(reply(0, b"locked"));
                }
                #[cfg(windows)]
                let mut command = {
                    let mut c = Command::new("powershell.exe");
                    c.args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "Start-Sleep -Seconds 30",
                    ]);
                    c
                };
                #[cfg(not(windows))]
                let mut command = {
                    let mut c = Command::new("sh");
                    c.args(["-c", "sleep 30"]);
                    c
                };
                command.stdin(Stdio::null());
                run(command, None, end)
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < READ_WAIT);
        assert!(error.to_string().contains(UNLOCK));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "opens a disposable keychain's unlock dialog; GitHub-hosted Mac only"]
    fn locked_disposable_keychain_is_bounded_retries_once_and_recovers() {
        assert_eq!(
            std::env::var("RUNNER_ENVIRONMENT").as_deref(),
            Ok("github-hosted"),
            "run only on a disposable hosted Mac, never a person's login keychain"
        );
        let dir = tempfile::tempdir().unwrap();
        let keychain = dir.path().join("synthetic.keychain-db");
        let path = keychain.to_str().unwrap();
        let security = |args: &[&str]| {
            let mut c = Command::new("/usr/bin/security");
            c.args(args);
            let out = run(c, None, Instant::now() + READ_WAIT).unwrap();
            assert_eq!(
                out.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let mut c = Command::new("/usr/bin/security");
                c.arg("delete-keychain").arg(&self.0);
                let _ = run(c, None, Instant::now() + READ_WAIT);
            }
        }
        security(&["create-keychain", "-p", "synthetic-password", path]);
        let _remove = Remove(keychain.clone());
        security(&[
            "add-generic-password",
            "-s",
            "ouro.test",
            "-a",
            "synthetic",
            "-w",
            "synthetic-value",
            path,
        ]);
        security(&["lock-keychain", path]);
        let gate = ReadGate::default();
        let mut finds = 0;
        let script = LOCK_STATUS_SCRIPT.replace(
            "$.SecKeychainCopyDefault(keychain)",
            &format!(
                "$.SecKeychainOpen({}, keychain)",
                serde_json::to_string(path).unwrap()
            ),
        );
        let mut invoke = |program: &str, args: &[&str], end| {
            let mut c = Command::new(program);
            if program == "/usr/bin/osascript" {
                c.args(["-l", "JavaScript", "-e", &script]);
            } else {
                finds += 1;
                c.args(args).arg(path);
            }
            run(c, None, end)
        };
        let start = Instant::now();
        let first = gate.read(FIND, start + READ_WAIT, &mut invoke);
        assert!(
            first.is_err(),
            "a locked fixture must not return its secret"
        );
        let first = first.err().unwrap();
        assert!(first.to_string().contains(UNLOCK), "{first}");
        for _ in 0..2 {
            let error = gate
                .read(FIND, Instant::now() + READ_WAIT, &mut invoke)
                .err()
                .unwrap();
            assert!(error.to_string().contains("already asked"), "{error}");
        }
        security(&["unlock-keychain", "-p", "synthetic-password", path]);
        let opened = gate
            .read(FIND, Instant::now() + READ_WAIT, &mut invoke)
            .unwrap();
        assert_eq!(opened.code, Some(0));
        assert_eq!(opened.stdout.trim_ascii(), b"synthetic-value");
        assert_eq!(
            finds, 2,
            "one locked attempt, no retry prompts, one unlocked read"
        );
        eprintln!(
            "Disposable Mac keychain: bounded locked read, two retries without another find, unlocked read recovered the synthetic value; elapsed {:?}",
            start.elapsed()
        );
    }
}
