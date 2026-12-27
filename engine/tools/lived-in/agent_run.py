"""One private owner for a test world's directory and foreground processes (POSIX).

The owner starts before the directory exists. Only the caller holds the other end of
the pipe, so even SIGKILL during a spawn leaves someone to stop and reap that child.
"""

from __future__ import annotations

import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from multiprocessing import Pipe
from multiprocessing.connection import Connection
from pathlib import Path
from typing import Any, Dict, List, Optional


class AgentRun:
    def __init__(self, label: str, bundle: str, socket_limit: int, keep: bool) -> None:
        self.pipe, remote = Pipe()
        with remote:
            fd = remote.fileno()
            self.owner = subprocess.Popen(
                [sys.executable, "-B", __file__, str(fd)], pass_fds=(fd,),
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True)
        try:
            self.root = self.request("create", label, bundle, socket_limit, keep)
        except BaseException:
            self.pipe.close()
            self.owner.wait()
            raise

    def request(self, action: str, *args: Any) -> Any:
        self.pipe.send((action, *args))
        answer = self.pipe.recv()
        if isinstance(answer, Exception):
            raise answer
        return answer

    def spawn(self, command: List[str], env: Dict[str, str], log: Path) -> Child:
        index, pid = self.request("spawn", command, env, log)
        return Child(self, index, pid)

    def finish(self, keep: bool) -> None:
        try:
            if keep:
                self.request("keep")
        finally:
            self.pipe.close()
            if self.owner.wait() != 0:
                raise RuntimeError(f"could not finish the test run at {self.root}")


class Child:
    """Use the owner's Popen handle, never a PID from a file or a previous run."""

    def __init__(self, run: AgentRun, index: int, pid: int) -> None:
        self.run, self.index, self.pid = run, index, pid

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


def _check(owned: Dict[Path, int]) -> None:
    for path, fd in owned.items():
        if not os.path.samestat(os.fstat(fd), path.lstat()):
            raise OSError(f"{path} was replaced; leaving it untouched")


def _remove(owned: Dict[Path, int]) -> None:
    _check(owned)
    # Empty the bundle first, then its parent. Never traverse a replacement at either name.
    for path, fd in reversed(owned.items()):
        # Only this private process changes directory. This also works before
        # Python 3.11, when rmtree didn't take a directory descriptor.
        os.fchdir(fd)
        with os.scandir(".") as entries:
            for entry in entries:
                if path / entry.name in owned:
                    raise OSError(f"{path / entry.name} was replaced; leaving it untouched")
                if entry.is_dir(follow_symlinks=False):
                    shutil.rmtree(entry.name)
                else:
                    os.unlink(entry.name)
        _check({path: fd})
        path.rmdir()


def _signal(child: subprocess.Popen, sig: int) -> None:
    # Each foreground child leads a new session. Only signal its group while its
    # unreaped PID still belongs to us, including any helpers it started.
    if child.poll() is None:
        try:
            os.killpg(child.pid, sig)
        except ProcessLookupError:
            child.wait()


def _stop(child: subprocess.Popen) -> None:
    # Keep the lived-in runner's five-second grace period for each foreground process.
    _signal(child, signal.SIGTERM)
    try:
        child.wait(timeout=5)
    except subprocess.TimeoutExpired:
        _signal(child, signal.SIGKILL)
        child.wait(timeout=5)


def _command(pipe: Connection, command: List[str], env: Dict[str, str],
             timeout: float) -> subprocess.CompletedProcess:
    child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, env=env, start_new_session=True,
                             encoding="utf-8", errors="replace")
    try:
        deadline = time.monotonic() + timeout
        while not pipe.poll():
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
            _stop(child)


def _serve(pipe: Connection) -> None:
    children: List[subprocess.Popen] = []
    owned: Dict[Path, int] = {}
    keep = False
    with ExitStack() as handles, ExitStack() as processes:
        try:
            _, label, bundle, limit, keep = pipe.recv()
        except (EOFError, OSError):
            return  # The caller disappeared before requesting a directory.
        try:
            root = _create(label, bundle, limit)
            (root / bundle).mkdir()
            for path in (root, root / bundle):
                owned[path] = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
                handles.callback(os.close, owned[path])
        except (OSError, ValueError) as err:
            pipe.send(err)
            return
        try:
            pipe.send(root)
            while True:
                action, *args = pipe.recv()
                try:
                    if action == "spawn":
                        command, env, log = args
                        _check(owned)
                        with log.open("ab") as output:
                            child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                                     stdout=output, stderr=subprocess.STDOUT,
                                                     start_new_session=True)
                        processes.callback(_stop, child)
                        children.append(child)
                        answer = len(children) - 1, child.pid
                    elif action == "run":
                        _check(owned)
                        answer = _command(pipe, *args)
                    elif action == "poll":
                        answer = children[args[0]].poll()
                    elif action == "wait":
                        answer = children[args[0]].wait(timeout=args[1])
                    elif action == "stop":
                        answer = _stop(children[args[0]])
                    elif action == "kill":
                        answer = _signal(children[args[0]], signal.SIGKILL)
                    elif action == "check":
                        answer = _check(owned)
                    elif action == "keep":
                        keep = True
                        answer = None
                    else:
                        raise ValueError(f"unknown operation: {action}")
                except (OSError, subprocess.TimeoutExpired) as err:
                    answer = err
                pipe.send(answer)
        except (EOFError, OSError):
            # A caller killed partway through a message gives recv() a short
            # read (OSError), not a clean EOF. Both end this private run.
            pass
        processes.close()
        if owned and not keep:
            _remove(owned)


if __name__ == "__main__":
    try:
        with Connection(int(sys.argv[1])) as channel:
            _serve(channel)
    except (OSError, subprocess.TimeoutExpired) as err:
        sys.exit(f"[lived-in] could not clean up the test agent: {err}")
