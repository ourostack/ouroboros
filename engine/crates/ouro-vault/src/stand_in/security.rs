//! A stand-in for the macOS keychain tool. It records only operations and PIDs.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub struct Security {
    dir: PathBuf,
}

impl Security {
    /// Run just this case under a private Linux subreaper. An early return from a broken
    /// writer can leave a zombie until the test process itself exits.
    pub fn case(scenario: &str, check: impl FnOnce(Self)) {
        const CHILD: &str = "isolated-keychain-check:";
        let arg = std::env::args_os().next().expect("test executable");
        if let Some(selected) = arg.to_str().and_then(|name| name.strip_prefix(CHILD)) {
            if selected == scenario {
                let here = std::env::current_dir().expect("private working directory");
                for key in ["HOME", "PATH", "TMPDIR"] {
                    assert_eq!(std::env::var_os(key).as_deref(), Some(here.as_os_str()));
                }
                assert!(fs::read_dir(&here).expect("empty home").next().is_none());
                check(Self::new(&here, scenario));
                fs::write(here.join("checked"), []).expect("record the selected case");
            }
            return;
        }

        // #3492 review, 2026-12-25: 5 s executable check + 20 s supervisor + 5 s cleanup.
        // Leave another inner-case budget (10 s) for startup before the last backstop.
        let until = Instant::now() + Duration::from_secs(40);
        let mut command = Command::new("/usr/bin/python3");
        command
            .args(["-ISB", "-c", SUPERVISOR])
            .arg(std::env::temp_dir().canonicalize().expect("test temp dir"))
            .arg(std::env::current_exe().expect("test binary"))
            .arg(format!("{CHILD}{scenario}"))
            .arg(std::thread::current().name().expect("test name"))
            .env_clear();
        let result = ouro_core::ouro_cli::output_for_stand_in(&mut command, None, &|| {
            Instant::now() >= until
        })
        .expect("cleanup_pending: no verified exit from the private /usr/bin/python3 supervisor");
        assert!(
            result.status.success(),
            "{scenario}: {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        );
        if scenario == "stuck-supervisor" {
            assert_eq!(result.stdout, b"supervisor and its child reaped\n");
        }
    }

    fn new(dir: &Path, scenario: &str) -> Self {
        assert!(dir.is_absolute());
        let fake = Self { dir: dir.into() };
        if scenario == "uninstalled" {
            assert!(
                !dir.join("security")
                    .try_exists()
                    .expect("check the fixture")
            );
        } else {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if scenario == "non-executable" {
                    0o600
                } else {
                    0o700
                })
                .open(dir.join("security"))
                .expect("create the stand-in");
            let mode = serde_json::to_string(scenario).expect("encode the scenario");
            file.write_all(SCRIPT.replace("SCENARIO", &mode).as_bytes())
                .expect("write the stand-in");
        }
        fake
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(self.dir.join("security"));
        command
            .env_clear()
            .env("PATH", &self.dir)
            .env("HOME", &self.dir);
        command
    }

    pub fn assert_reaped(&self, expected: &[&str]) {
        let log = self.dir.join("calls");
        if expected.is_empty() {
            assert!(!log.try_exists().expect("check the call log"));
            return;
        }
        let calls = fs::read_to_string(log).expect("the stand-in must actually run");
        assert!(
            Path::new("/proc/self/stat").is_file(),
            "PID evidence needs procfs"
        );
        let mut operations = Vec::new();
        for line in calls.lines() {
            let (op, pid) = line.split_once(' ').expect("operation and PID");
            let pid: u32 = pid.parse().expect("stand-in PID");
            let process = PathBuf::from(format!("/proc/{pid}"));
            assert!(
                !process.try_exists().expect("check PID"),
                "{op} {pid} not reaped"
            );
            operations.push(op);
        }
        assert_eq!(operations, expected, "keychain stand-in operations");
    }
}

#[cfg(test)]
#[test]
fn a_stuck_supervisor_and_its_child_are_both_reaped() {
    Security::case("stuck-supervisor", |_| {});
}

// The ten-second safety net from stalled_lookup_stops_and_reaps_the_helper encloses one
// case. Give the stand-in half of it so even the pre-fix wait can finish before the case
// deadline. Cleanup gets the remaining half again if a child was left behind.
const SUPERVISOR: &str = r#"
import ctypes, os, re, signal, subprocess, sys, tempfile, time
_, tmp, binary, marker, test, *case = sys.argv
canary = marker == 'isolated-keychain-check:stuck-supervisor'
holder = marker == 'isolated-keychain-check:pipe-holder'
PR_SET_CHILD_SUBREAPER = 36
children = '/proc/self/task/%d/children' % os.getpid()
signal.signal(signal.SIGCHLD, signal.SIG_DFL)
if not os.path.isfile(children) or ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0):
    sys.exit('cannot supervise orphaned fixture processes')
def finish(child):
    # Only adopted processes can remain after this exact child has been waited for.
    end = time.monotonic() + 5
    if child.poll() is None:
        child.kill()
    try:
        child.wait(timeout=max(0, end - time.monotonic()))
    except subprocess.TimeoutExpired:
        sys.exit('cleanup_pending: direct test child not reaped')
    adopted = []
    forced = False
    # Closing stdin wakes the writer before Python finishes exiting. Reserve half the
    # remaining cleanup window for forced termination and reaping if it stays alive.
    natural_until = (time.monotonic() + end) / 2
    while True:
        try:
            pid, status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            break
        if time.monotonic() >= end:
            sys.exit('cleanup_pending: fixture descendants remain')
        if pid:
            adopted.append((pid, os.waitstatus_to_exitcode(status)))
            continue
        if (marker == 'isolated-keychain-check:broken-pipe' or holder) and time.monotonic() < natural_until:
            time.sleep(0.01)
            continue
        # Only this single-threaded supervisor reaps its children. Recheck ownership
        # before signalling a live adopted child; an exited child stays waitable.
        with open(children) as f:
            for pid in map(int, f.read().split()):
                if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
                    forced = True
                    os.kill(pid, signal.SIGKILL)
        time.sleep(0.01)
    if any(os.path.exists('/proc/%d' % pid) for pid in [child.pid, *(p for p, _ in adopted)]):
        sys.exit('cleanup_pending: PID still visible')
    if forced and not canary:
        sys.exit('fixture leaked children; forced cleanup is not lifecycle evidence')
    return adopted

def verified_kill(home, adopted):
    with open(os.path.join(home, 'descendant')) as f:
        return adopted == [(int(f.read()), -signal.SIGKILL)]

def supervise(home):
    env = dict(HOME=home, PATH=home, TMPDIR=home)
    child = subprocess.Popen([marker, '--exact', test, '--nocapture', '--test-threads=1'],
                             executable=binary, cwd=home, env=env, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    timed_out = False
    try:
        output, errors = child.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        timed_out = True
        print('fixture timeout', file=sys.stderr, flush=True)
    finally:
        try:
            adopted = finish(child)
        except Exception:
            sys.exit('cleanup_pending: could not verify child cleanup')
        finally:
            child.stdout.close()
            child.stderr.close()
    if timed_out:
        sys.exit('adopted children reaped after timeout: %d' % len(adopted))
    lines = output.decode().splitlines()
    if lines.count('running 1 test') != 1:
        sys.exit('fixture discovery failed')
    if child.returncode == 101 and lines.count('test %s ... FAILED' % test) == 1 and \
            len(re.findall(rb'(?m)^test result: FAILED\. 0 passed; 1 failed; 0 ignored;', output)) == 1:
        if adopted:
            # Only a single adopted PID matching the only logged add can be attributed to it.
            calls = os.path.join(home, 'calls')
            if len(adopted) != 1 or not os.path.isfile(calls):
                sys.exit('fixture leaked children; supervisor reaped %s' % adopted)
            pid, code = adopted[0]
            with open(calls) as f:
                if f.read() != 'add %d\n' % pid:
                    sys.exit('fixture leaked children; supervisor reaped %s' % adopted)
            print('fixture reaped add: %s pid=%d exit=%d' % (test, pid, code),
                  file=sys.stderr, flush=True)
        sys.stderr.buffer.write(errors)
        sys.stderr.buffer.flush()
        sys.exit('fixture libtest failed: %s' % test)
    if holder:
        if not verified_kill(home, adopted):
            sys.exit('the pipe holder was not stopped and reaped')
    elif adopted:
        sys.exit('fixture leaked children; supervisor reaped %s' % adopted)
    if child.returncode or lines.count('test %s ... ok' % test) != 1 or \
            not os.path.isfile(os.path.join(home, 'checked')):
        sys.exit('fixture setup or result invalid')

if case and canary:
    pid = os.fork()
    if not pid:
        signal.alarm(5)
        signal.pause()
        os._exit(3)
    with open(os.path.join(case[0], 'descendant'), 'x') as f:
        print(pid, file=f)
    signal.pause()
elif case:
    supervise(case[0])
else:
    # A separate subreaper owns the temp directory and any descendants left by a stuck
    # supervisor. It must outlive the inner test and the supervisor's cleanup window.
    with tempfile.TemporaryDirectory(dir=tmp) as home:
        probe = os.path.join(home, 'executable-check')
        with open(probe, 'x') as f:
            f.write('#!/usr/bin/python3 -ISB\n')
        os.chmod(probe, 0o700)
        subprocess.run([probe], env={}, stdin=subprocess.DEVNULL, check=True, timeout=5)
        os.unlink(probe)
        supervisor = subprocess.Popen([*sys.orig_argv, home], cwd=home, env={})
        timed_out = False
        try:
            # The failure control must time out before the descendant's five-second alarm.
            status = supervisor.wait(timeout=2 if canary else 20)
        except subprocess.TimeoutExpired:
            timed_out = True
            print('TIMEOUT: keychain test supervisor', file=sys.stderr, flush=True)
        finally:
            adopted = finish(supervisor)
        if canary:
            if not timed_out or supervisor.returncode != -signal.SIGKILL or not verified_kill(home, adopted):
                sys.exit('supervisor failure control did not observe both required exits')
            print('supervisor and its child reaped')
        elif adopted:
            sys.exit('fixture leaked children past the inner supervisor')
        elif timed_out or status:
            sys.exit(1)
"#;

const SCRIPT: &str = r#"#!/usr/bin/python3 -ISB
import os, signal, sys
signal.alarm(5)
folder = os.path.dirname(__file__)
if os.environ.get('PATH') != folder or os.environ.get('HOME') != folder:
    sys.exit('fixture environment was not isolated at spawn')
mode = SCENARIO
op = {('default-keychain',): 'probe', ('-i',): 'add'}.get(tuple(sys.argv[1:]), 'unexpected')
with open(os.path.join(folder, 'calls'), 'a') as calls:
    print(op, os.getpid(), file=calls)
if op == 'probe':
    if mode == 'missing':
        print('security: SecKeychainCopyDefault: A default keychain could not be found.', file=sys.stderr)
        sys.exit(1)
    if mode == 'refused':
        print('User interaction is not allowed.', file=sys.stderr)
        sys.exit(1)
    if mode == 'mixed':
        print('Operation not permitted: A default keychain could not be found.', file=sys.stderr)
        sys.exit(1)
    if mode == 'stopped':
        os.kill(os.getpid(), signal.SIGTERM)
    if mode == 'slow-probe':
        signal.pause()
    if mode in ('empty', 'malformed'):
        print('  ""' if mode == 'empty' else 'not a path')
        sys.exit(0)
    name = b'login \xff.keychain-db' if mode == 'non-utf8' else b'login keychain.db'
    path = os.path.join(os.fsencode(folder), name)
    if mode == 'directory':
        os.mkdir(path)
    elif mode != 'missing-file':
        with open(path, 'xb'):
            pass
    sys.stdout.buffer.write(b'    "' + path + b'"\n')
elif op == 'add':
    if mode == 'broken-pipe':
        os.close(0)
        sys.exit(0)
    if mode == 'blocked-input':
        signal.pause()
    if not sys.stdin.buffer.readline().startswith(b'add-generic-password -U '):
        sys.exit(2)
    if mode == 'pipe-holder':
        pid = os.fork()
        if not pid:
            signal.alarm(5)
            signal.pause()
            os._exit(3)
        with open(os.path.join(folder, 'descendant'), 'x') as f:
            print(pid, file=f)
        os._exit(0)
    if mode == 'slow-save':
        signal.pause()
    if mode == 'write-refused':
        sys.exit(51)
    if mode == 'cancelled':
        sys.exit(128)
else:
    sys.exit(2)
"#;
