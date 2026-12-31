"""One private owner for a test world's directory and foreground processes (POSIX).

The owner starts before the directory exists. Only the caller holds the other end of
the pipe, so even SIGKILL during a spawn leaves someone to stop and reap that child.
"""

from __future__ import annotations

import ctypes
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from multiprocessing import Pipe
from multiprocessing.connection import Connection
from pathlib import Path
from threading import Lock
from typing import Any, BinaryIO, Callable, Dict, List, Optional
from weakref import WeakSet


_caller_pipes: WeakSet[Connection] = WeakSet()


def _after_fork() -> None:
    for pipe in _caller_pipes:
        pipe.close()


# windows_startup.py imports this file through run_lived_in.py, and Windows has no fork.
if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_after_fork)


class AgentRun:
    def __init__(self, label: str, bundle: str, socket_limit: int, keep: bool,
                 timeout: float) -> None:
        self.timeout = timeout
        self.lock = Lock()
        self.pipe, remote = Pipe()
        _caller_pipes.add(self.pipe)
        with remote:
            fd = remote.fileno()
            self.owner = subprocess.Popen(
                [sys.executable, "-B", __file__, str(fd), str(os.getpid())], pass_fds=(fd,),
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True)
        try:
            self.root = self.request("create", label, bundle, socket_limit, keep)
        except BaseException:
            self.pipe.close()
            self.owner.wait(timeout=self.timeout)
            raise

    def request(self, action: str, *args: Any) -> Any:
        with self.lock:
            self.pipe.send((action, *args))
            answer = self.pipe.recv()
        if isinstance(answer, Exception):
            raise answer
        return answer

    def spawn(self, command: List[str], env: Dict[str, str], log: Path) -> Child:
        index, pid = self.request("spawn", command, env, log)
        return Child(self, index, pid, command)

    def mkdir(self, path: Path) -> None:
        self.request("mkdir", path.relative_to(self.root))

    def write(self, path: Path, text: str) -> None:
        self.request("write", path, text.encode("utf-8"))

    def finish(self, keep: bool) -> None:
        try:
            if keep:
                self.request("keep")
        finally:
            # A duplicate of this socket in another process need not close
            # before the caller can finish its run.
            try:
                with socket.fromfd(self.pipe.fileno(), socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                    sock.shutdown(socket.SHUT_WR)
            finally:
                self.pipe.close()
                if self.owner.wait(timeout=self.timeout) != 0:
                    raise RuntimeError(f"could not finish the test run at {self.root}")


class Child:
    """Use the owner's Popen handle, never a PID from a file or a previous run."""

    def __init__(self, run: AgentRun, index: int, pid: int, command: List[str]) -> None:
        self.run, self.index, self.pid, self.command = run, index, pid, command

    def poll(self) -> Optional[int]:
        return self.run.request("poll", self.index)

    def wait(self, timeout: float) -> int:
        return self.run.request("wait", self.index, timeout)

    def stop(self) -> None:
        self.run.request("stop", self.index)

    def kill(self) -> None:
        self.run.request("kill", self.index)


def _create(label: str, bundle: str, socket_limit: int) -> Path:
    if not label or Path(label).name != label or label == "..":
        raise ValueError(f"invalid scenario name: {label!r}")
    if not bundle or Path(bundle).name != bundle or bundle == "..":
        raise ValueError(f"invalid test bundle name: {bundle!r}")
    for base in (None, "/tmp"):
        root = Path(tempfile.mkdtemp(prefix=f"ouro-lived-in-{label.lower()}-", dir=base)).absolute()
        if len(os.fsencode(root / bundle / "state/sense.sock")) <= socket_limit:
            return root
        root.rmdir()
    raise OSError("no temp directory is short enough for the sense socket path")


class _Files:
    """Pin each directory the harness creates, not just the outer bundle."""

    def __init__(self, root: Path, handles: ExitStack) -> None:
        self.root = root
        self.handles = handles
        # The system temp base itself can be a symlink (notably /tmp on macOS).
        self.parent = self._open(root.parent.resolve(strict=True))
        self.dirs = {Path("."): self._open(root.name, self.parent)}
        self.outputs: Dict[Path, BinaryIO] = {}

    def _open(self, name: Path | str, parent: Optional[int] = None) -> int:
        fd = os.open(name, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
        self.handles.callback(os.close, fd)
        return fd

    def mkdir(self, relative: Path) -> None:
        if relative.is_absolute() or ".." in relative.parts:
            raise ValueError(f"not a test directory: {relative}")
        self.check()
        current = Path(".")
        for name in relative.parts:
            fd = self.dirs[current]
            current /= name
            if current not in self.dirs:
                os.mkdir(name, mode=0o700, dir_fd=fd)
                self.dirs[current] = self._open(name, fd)

    def check(self, location: Optional[Path] = None) -> None:
        for relative, fd in self.dirs.items():
            path = (location or self.root) / relative
            if not os.path.samestat(os.fstat(fd), path.lstat()):
                raise OSError(f"{path} was replaced; leaving it untouched")
        for relative, output in self.outputs.items():
            path = (location or self.root) / relative
            original = os.fstat(output.fileno())
            if original.st_nlink != 1 or not os.path.samestat(original, path.lstat()):
                raise OSError(f"{path} was replaced or linked; leaving it untouched")

    def output(self, path: Path) -> BinaryIO:
        self.check()
        relative = path.relative_to(self.root)
        if relative not in self.outputs:
            flags = os.O_CREAT | os.O_EXCL | os.O_APPEND | os.O_WRONLY | os.O_NOFOLLOW
            fd = os.open(relative.name, flags, 0o600, dir_fd=self.dirs[relative.parent])
            self.outputs[relative] = self.handles.enter_context(os.fdopen(fd, "ab"))
        return self.outputs[relative]

    def _check_tree(self, location: Path) -> None:
        self.check(location)
        # Unlike the agent's private working directories, these contain only
        # directories created explicitly through mkdir, never runtime subtrees.
        for parent in (Path("."), Path("logs"), Path("secrets")):
            if parent not in self.dirs:
                continue
            with os.scandir(self.dirs[parent]) as entries:
                for entry in entries:
                    relative = parent / entry.name
                    if entry.is_dir(follow_symlinks=False) and relative not in self.dirs:
                        raise OSError(f"unowned directory: {location / relative}")

    def _restore(self, fd: int, stage: Path) -> None:
        # A swap just before detachment may have moved someone else's tree.
        # Restore it without ever overwriting a second arrival at the old name.
        libc = ctypes.CDLL(None, use_errno=True)
        if sys.platform == "darwin":
            rename, exclusive = libc.renameatx_np, 4  # RENAME_EXCL
        else:
            rename, exclusive = libc.renameat2, 1  # RENAME_NOREPLACE
        if rename(fd, b"tree", self.parent, os.fsencode(self.root.name), exclusive):
            raise OSError(ctypes.get_errno(), f"could not restore {self.root}; preserved {stage / 'tree'}")

    def remove(self) -> None:
        self._check_tree(self.root)
        # Detach once, then verify the moved tree before touching its contents.
        # A late arrival at the public name is never a target of rmtree or rmdir.
        stage = Path(tempfile.mkdtemp(prefix="ouro-lived-in-removing-", dir=self.root.parent))
        fd = self._open(stage.name, self.parent)
        os.rename(self.root.name, "tree", src_dir_fd=self.parent, dst_dir_fd=fd)
        try:
            os.fchdir(fd)
            try:
                self._check_tree(Path("tree"))
            except OSError:
                self._restore(fd, stage)
                raise
            # A process that left our groups may write here for a moment longer.
            deadline = time.monotonic() + 5
            while True:
                try:
                    shutil.rmtree("tree")
                    break
                except OSError as err:
                    if time.monotonic() >= deadline:
                        self._restore(fd, stage)
                        raise OSError(f"could not remove {self.root}: {err}") from err
                    time.sleep(0.1)
        finally:
            os.fchdir(self.parent)
            if not os.listdir(fd):
                if not os.path.samestat(os.fstat(fd), stage.lstat()):
                    raise OSError(f"{stage} was replaced; leaving it untouched")
                os.rmdir(stage.name, dir_fd=self.parent)


def _group_args(group: int) -> Dict[str, Any]:
    if sys.version_info >= (3, 11):
        return {"process_group": group}
    # The dedicated owner is single threaded, including on older Python.
    return {"preexec_fn": lambda: os.setpgid(0, group)}


class _Group:
    """Keep an unreaped group leader of our own even after the program exits."""

    def __init__(self, command: List[str], env: Dict[str, str], **streams: Any) -> None:
        # The leader inherits an ignored SIGTERM, so it runs until the final SIGKILL. macOS
        # answers EPERM for a group whose members have all exited but aren't reaped yet.
        restore = signal.signal(signal.SIGTERM, signal.SIG_IGN)
        try:
            self.anchor = subprocess.Popen(
                [sys.executable, "-B", "-c", "import sys; sys.stdin.buffer.read()"],
                stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                **_group_args(0))
        finally:
            signal.signal(signal.SIGTERM, restore)
        try:
            self.child = subprocess.Popen(command, stdin=subprocess.DEVNULL, env=env,
                                          **streams, **_group_args(self.anchor.pid))
        except BaseException:
            self.anchor.stdin.close()
            self.anchor.wait()
            raise

    def signal(self, sig: int) -> None:
        if self.anchor.returncode is None:
            try:
                os.killpg(self.anchor.pid, sig)
            except ProcessLookupError:
                pass  # All members have already exited.

    def stop(self) -> None:
        if self.anchor.returncode is not None:
            return
        self.signal(signal.SIGTERM)
        try:
            # Keep the runner's existing five-second grace period.
            self.child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        # A worker can outlive the program and ignore TERM. Kill the group
        # before reaping the anchor, so its numeric ID cannot have been reused.
        self.signal(signal.SIGKILL)
        self.anchor.stdin.close()
        self.child.wait(timeout=5)
        self.anchor.wait(timeout=5)
        if sys.platform == "linux":
            deadline = time.monotonic() + 5
            while True:
                try:
                    pid, _ = os.waitpid(-self.anchor.pid, os.WNOHANG)
                except ChildProcessError:
                    break
                if not pid:
                    if time.monotonic() >= deadline:
                        raise subprocess.TimeoutExpired(self.child.args, 5)
                    time.sleep(0.01)


def _stop_adopted() -> None:
    """Linux gives the owner every orphan of this run, those that left our groups included. Call
    it once the groups are gone: whatever child is left was started by this run's programs."""
    listing = Path(f"/proc/self/task/{os.getpid()}/children")
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        for pid in listing.read_text().split():
            # Ours and not reaped yet, so the number can't belong to anyone else.
            os.kill(int(pid), signal.SIGKILL)
        try:
            while os.waitpid(-1, os.WNOHANG)[0]:
                pass
        except ChildProcessError:
            return
        time.sleep(0.01)
    raise TimeoutError("some are still running")


def _command(pipe: Connection, caller: int, command: List[str], env: Dict[str, str],
             timeout: float) -> subprocess.CompletedProcess:
    group = _Group(command, env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                   encoding="utf-8", errors="replace")
    child = group.child
    try:
        deadline = time.monotonic() + timeout
        while os.getppid() == caller and not pipe.poll():
            try:
                # Check for caller death at the runner's usual wait_until cadence.
                out, err = child.communicate(timeout=min(deadline - time.monotonic(), 0.1))
                return subprocess.CompletedProcess(command, child.returncode, out, err)
            except subprocess.TimeoutExpired:
                if time.monotonic() >= deadline:
                    raise
        raise EOFError
    finally:
        with child:
            group.stop()


def _transfer(caller: int, operation: Callable[..., Any], *args: Any) -> Any:
    # Readability doesn't guarantee a whole frame. Interrupt even a blocked
    # recv/send when a non-Python fork retains the dead caller's socket.
    def check_parent(*_: Any) -> None:
        if os.getppid() != caller:
            raise EOFError

    check_parent()
    signal.signal(signal.SIGALRM, check_parent)
    # Use the runner's wait_until cadence, only in the private owner's IPC.
    signal.setitimer(signal.ITIMER_REAL, 0.1, 0.1)
    try:
        return operation(*args)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)


def _serve(pipe: Connection, caller: int) -> None:
    # The launching thread's mask survives exec. Only the private owner needs
    # its alarm unblocked to interrupt a send or receive after caller death.
    signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGALRM})
    children: List[_Group] = []
    keep = False
    with ExitStack() as handles, ExitStack() as processes:
        try:
            _, label, bundle, limit, keep = _transfer(caller, pipe.recv)
        except (EOFError, OSError):
            return  # The caller disappeared before requesting a directory.
        try:
            if sys.platform == "linux":
                # PR_SET_CHILD_SUBREAPER: only this private owner adopts and
                # waits for orphaned workers, not the user's test process.
                if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
                    raise OSError(ctypes.get_errno(), "cannot adopt test workers")
            root = _create(label, bundle, limit)
            files = _Files(root, handles)
            files.mkdir(Path(bundle))
        except (OSError, ValueError) as err:
            _transfer(caller, pipe.send, err)
            return
        try:
            _transfer(caller, pipe.send, root)
            while True:
                action, *args = _transfer(caller, pipe.recv)
                try:
                    if action == "spawn":
                        command, env, log = args
                        group = _Group(command, env, stdout=files.output(log), stderr=subprocess.STDOUT)
                        processes.callback(group.stop)
                        children.append(group)
                        answer = len(children) - 1, group.child.pid
                    elif action == "run":
                        files.check()
                        answer = _command(pipe, caller, *args)
                    elif action == "poll":
                        answer = children[args[0]].child.poll()
                    elif action == "wait":
                        answer = children[args[0]].child.wait(timeout=args[1])
                    elif action == "stop":
                        answer = children[args[0]].stop()
                    elif action == "kill":
                        answer = children[args[0]].child.kill()
                    elif action == "check":
                        answer = files.check()
                    elif action == "mkdir":
                        answer = files.mkdir(*args)
                    elif action == "write":
                        output = files.output(args[0])
                        output.write(args[1])
                        answer = output.flush()
                    elif action == "keep":
                        keep = True
                        answer = None
                    else:
                        raise ValueError(f"unknown operation: {action}")
                except (OSError, ValueError, subprocess.TimeoutExpired) as err:
                    answer = err
                _transfer(caller, pipe.send, answer)
        except (EOFError, OSError):
            # A caller killed partway through a message gives recv() a short
            # read (OSError), not a clean EOF. Both end this private run.
            pass
        try:
            processes.close()
        finally:  # One that won't stop is still an error, but keeps neither the rest nor the files.
            if sys.platform == "linux":
                try:
                    _stop_adopted()
                except OSError as err:
                    print(f"[lived-in] could not stop every process of {root}: {err}", file=sys.stderr)
            if not keep:
                files.remove()


if __name__ == "__main__":
    try:
        with Connection(int(sys.argv[1])) as channel:
            _serve(channel, int(sys.argv[2]))
    except (OSError, subprocess.TimeoutExpired) as err:
        sys.exit(f"[lived-in] could not clean up the test agent: {err}")
