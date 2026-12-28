"""Exercise the lived-in runner from disposable scripts, not the installed agent."""

import contextlib
import io
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import agent_run
import run_lived_in as li


DAEMON = """\
import http.server, json, os, signal, subprocess, sys
from pathlib import Path

assert sys.argv[1:4] == ["up", "--foreground", "--bundle"]
state = Path(sys.argv[4]) / "state"

class Health(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path == "/v1/health"
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"ok":true}')

    def do_POST(self):
        assert self.path == "/v1/actions/shutdown"
        self.send_response(200)
        self.end_headers()

with http.server.HTTPServer(("127.0.0.1", 0), Health) as server:
    server.timeout = 15
    worker = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(20)"])
    def stop(*_):
        raise SystemExit
    signal.signal(signal.SIGTERM, stop)
    try:
        (state / "sense-tokens").mkdir()
        (state / "sense-tokens/imessage.token").touch()
        (state / "daemon.json").write_text(json.dumps({
            "pid": os.getpid(), "worker": worker.pid, "token": "fixture",
            "addr": "127.0.0.1:" + str(server.server_port)}))
        server.handle_request()
        server.handle_request()
    finally:
        worker.terminate()
        worker.wait(timeout=5)
"""


CALLER = """
import json, os, signal, struct, subprocess, sys
from pathlib import Path
import run_lived_in as li

if "partial" in sys.argv or "reply" in sys.argv:
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGALRM})
with li.World("A", li.Context(Path(sys.argv[1]), keep_artifacts="keep" in sys.argv)) as w:
    if "start" in sys.argv:
        w.start_daemon()
    if "inherit" in sys.argv:
        observer = subprocess.Popen([sys.executable, "-c", sys.argv[-1], str(w.root), sys.argv[1]],
                                    pass_fds=(w._run.pipe.fileno(),), stdin=subprocess.DEVNULL,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if "partial" in sys.argv:
            os.write(w._run.pipe.fileno(), struct.pack("!i", 100) + b"x")
        if "reply" in sys.argv:
            command = [sys.executable, "-c", "print('x' * 2000000)"]
            w._run.pipe.send(("run", command, w.env, 5))
            assert w._run.pipe.poll(5)
    desc = w.descriptor()
    print(json.dumps([str(w.root), [desc["pid"], desc["worker"]] if desc else []]), flush=True)
    sys.stdin.readline()
if "inherit" in sys.argv:
    observer.wait(timeout=10)
"""


class AgentLifetimeTests(unittest.TestCase):
    def setUp(self):
        longest = "wXXXXXXXX/ouro-lived-in-warm-up-XXXXXXXX/synthetic-slugger.ouro/state/sense.sock"
        base = Path(tempfile.gettempdir())
        if len(os.fsencode(base / longest)) > li.MAX_SOCKET_PATH_BYTES:
            base = Path("/tmp")
        scratch = tempfile.TemporaryDirectory(prefix="w", dir=base)
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name)
        env = mock.patch.dict(os.environ, TMPDIR=str(self.base))
        env.start()
        self.addCleanup(env.stop)
        self.earlier = self.base / "ouro-lived-in-a-earlier"
        self.earlier.mkdir()
        (self.earlier / "note").write_text("unrelated")
        fake = self.base / "ouro-v2"
        fake.write_text(f"#!{sys.executable}\n" + DAEMON)
        fake.chmod(0o700)

    def caller(self, *args, interrupt=None, replace_root=False):
        with subprocess.Popen([sys.executable, "-B", "-c", CALLER, self.base, *args],
                              cwd=Path(__file__).parent, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
            try:
                self.assertTrue(select.select([proc.stdout], [], [], 15)[0], "no start report")
                line = proc.stdout.readline()
                if not line:
                    self.fail(proc.communicate(timeout=10)[1])
                path, pids = json.loads(line)
                root = Path(path)
                self.assertEqual(root.parent, self.base)
                self.assertTrue((root / f"{li.AGENT_NAME}.ouro/agent.json").is_file())
                self.assertEqual(len(pids), 2 if "start" in args else 0)
                for pid in pids:
                    self.assertTrue(li.pid_alive(pid))
                if replace_root:
                    original = root.rename(root.with_suffix(".moved"))
                    root.mkdir()
                    (root / "note").write_text("replacement")
                if interrupt:
                    proc.send_signal(interrupt)
                out, err = proc.communicate(timeout=15)
                self.assertEqual(proc.returncode, -interrupt if interrupt else 0, err)
                self.assertEqual(out, "")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=10)
        if replace_root:
            self.assertIn("replaced", err)
            self.assertEqual((root / "note").read_text(), "replacement")
            self.assertTrue(original.is_dir())
        elif "keep" in args:
            self.assertTrue((root / "logs/ouro-v2.log").is_file())
            self.assertIn(str(root), err)
        else:
            self.assertTrue(li.wait_until(lambda: not root.exists(), 5), f"left behind: {root}")
        for pid in pids:
            self.assertFalse(li.pid_alive(pid), f"still running: {pid}")
        self.assertEqual((self.earlier / "note").read_text(), "unrelated")

    def test_killed_before_starting_the_daemon_leaves_no_world(self):
        self.caller(interrupt=signal.SIGKILL)

    def test_inherited_socket_cannot_extend_normal_or_interrupted_lifetime(self):
        observer = """
import os, sys, time
from pathlib import Path
root, base = map(Path, sys.argv[1:])
deadline = time.monotonic() + 8
while root.exists() and time.monotonic() < deadline:
    time.sleep(0.05)
if not root.exists():
    (base / (root.name + ".observed")).write_text(str(os.getpid()))
"""
        for mode in ("normal", "idle", "partial", "reply"):
            with self.subTest(mode=mode):
                before = set(self.base.glob("*.observed"))
                self.caller("inherit", mode, observer, interrupt=None if mode == "normal" else signal.SIGKILL)
                self.assertTrue(li.wait_until(lambda: set(self.base.glob("*.observed")) - before, 5))
                [report] = set(self.base.glob("*.observed")) - before
                self.assertTrue(li.wait_until(lambda: report.stat().st_size, 5))

    def test_term_ignoring_worker_cannot_outlive_an_already_exited_leader(self):
        ready = self.base / "worker.pid"
        worker = ("import os, signal, time, pathlib; signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                  f"pathlib.Path({str(ready)!r}).write_text(str(os.getpid())); time.sleep(20)")
        program = self.base / "sense-imessage"
        program.write_text(f"#!{sys.executable}\nimport subprocess, sys\n"
                           f"subprocess.Popen([sys.executable, '-c', {worker!r}])\n")
        program.chmod(0o700)
        with li.World("A", li.Context(self.base)) as world:
            world.sense = world._spawn("sense-imessage", [])
            self.assertEqual(world.sense.wait(5), 0)
            self.assertTrue(li.wait_until(lambda: ready.exists() and ready.stat().st_size, 5))
            pid = int(ready.read_text())
            self.assertTrue(li.pid_alive(pid))
        self.assertTrue(li.wait_until(lambda: not li.pid_alive(pid), 5))
        self.assertFalse(world.root.exists())

    def test_killed_after_replacement_stops_the_children_without_touching_either_path(self):
        self.caller("start", interrupt=signal.SIGKILL, replace_root=True)

    def test_twenty_starts_including_five_killed_callers_leave_no_agents(self):
        for n in range(20):
            with self.subTest(start=n):
                self.caller("start", interrupt=signal.SIGKILL if n % 4 == 0 else None)

    def test_interrupt_and_keep_stop_the_children_but_only_keep_preserves_files(self):
        self.caller("start", interrupt=signal.SIGINT)
        self.caller("start", interrupt=signal.SIGTERM)
        self.caller("start", "keep")
        self.caller("start", "keep", interrupt=signal.SIGKILL)

    def test_exception_keeps_logs_but_not_the_daemon(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaisesRegex(RuntimeError, "no reply"):
            with li.World("A", li.Context(self.base)) as world:
                world.start_daemon()
                pid = world.daemon.pid
                raise RuntimeError("no reply")
        self.assertFalse(li.pid_alive(pid))
        self.assertIn(str(world.root), err.getvalue())
        self.assertTrue((world.logs / "ouro-v2.log").is_file())

    def test_failure_during_setup_reports_the_partial_world(self):
        with mock.patch.object(li, "write_synthetic_bundle", side_effect=OSError("write failed")), \
                mock.patch.object(li, "log") as logged, self.assertRaisesRegex(OSError, "write failed"):
            with li.World("A", li.Context(self.base)):
                self.fail("the world should not have started")
        [root] = [path for path in self.base.glob("ouro-lived-in-a-*") if path != self.earlier]
        self.assertIn(str(root), logged.call_args[0][0])

    def test_replaced_root_bundle_and_symlink_are_not_ours(self):
        for attr, link in (("root", False), ("bundle", False), ("root", True),
                           ("logs", False), ("state", False), ("home", True)):
            with self.subTest(attr=attr, link=link), self.assertRaisesRegex(OSError, "replaced"):
                with li.World("A", li.Context(self.base)) as world:
                    path = getattr(world, attr)
                    original = path.rename(path.with_suffix(".moved"))
                    if link:
                        path.symlink_to(original, target_is_directory=True)
                    else:
                        path.mkdir()
                    (path / "unrelated").write_text("not ours")
            self.assertEqual((path / "unrelated").read_text(), "not ours")
            self.assertTrue(original.is_dir())

    def test_renamed_nested_directory_spares_the_entire_world(self):
        with self.assertRaisesRegex(OSError, "replaced"):
            with li.World("A", li.Context(self.base)) as world:
                nested = world.bundle / "desk/_record/notes"
                nested.rename(self.base / "old-notes")
                nested.mkdir()
                (nested / "new").write_text("not ours")
        self.assertEqual((nested / "new").read_text(), "not ours")
        self.assertTrue((self.base / "old-notes/week.md").exists())
        self.assertTrue(world.logs.exists())

    def test_late_arrival_at_the_original_name_survives_removal(self):
        root = self.base / "fresh"
        root.mkdir()
        rename = os.rename

        def replace_after_detach(*args, **kwargs):
            rename(*args, **kwargs)
            root.mkdir()
            (root / "new").write_text("not ours")

        with contextlib.ExitStack() as handles:
            handles.callback(os.chdir, Path.cwd())
            files = agent_run._Files(root, handles)
            files.mkdir(Path("logs"))
            with mock.patch.object(os, "rename", replace_after_detach):
                files.remove()
        self.assertEqual((root / "new").read_text(), "not ours")

    def test_swap_during_detach_restores_the_replacement_without_deleting_it(self):
        root = self.base / "fresh"
        root.mkdir()
        original = self.base / "original"
        rename = os.rename

        def replace_before_detach(*args, **kwargs):
            rename(root, original)
            root.mkdir()
            (root / "new").write_text("not ours")
            rename(*args, **kwargs)

        with contextlib.ExitStack() as handles:
            handles.callback(os.chdir, Path.cwd())
            files = agent_run._Files(root, handles)
            files.mkdir(Path("logs"))
            with mock.patch.object(os, "rename", replace_before_detach), self.assertRaisesRegex(OSError, "replaced"):
                files.remove()
        self.assertEqual((root / "new").read_text(), "not ours")
        self.assertTrue((original / "logs").is_dir())

    def test_evidence_does_not_overwrite_a_substituted_file(self):
        target = self.earlier / "note"
        for name in ("artifacts.json", "logs/ouro-v2.log"):
            with self.subTest(name=name), self.assertRaises(FileExistsError):
                with li.World("A", li.Context(self.base, keep_artifacts=True)) as world:
                    (world.root / name).symlink_to(target)
                    if name.startswith("logs/"):
                        world.start_daemon()
            self.assertEqual(target.read_text(), "unrelated")

    def test_command_cannot_redirect_its_transcript_before_returning(self):
        fake = self.base / "ouro-v2"
        fake.write_text("""#!/bin/sh
set -eu
mv "$HOME/../logs" "$HOME/../moved"
mkdir "$HOME/../logs"
printf 'not ours' > "$HOME/../logs/ouro-v2-cli.log"
echo result
""")
        with self.assertRaisesRegex(OSError, "replaced"):
            with li.World("A", li.Context(self.base)) as world:
                world.run_cli("status")
        self.assertEqual((world.logs / "ouro-v2-cli.log").read_text(), "not ours")

    def test_shutdown_never_uses_a_replacement_even_if_it_claims_the_same_pid(self):
        with li.World("A", li.Context(self.base)) as world:
            world.start_daemon()
            pid = world.daemon.pid
            descriptor = world.descriptor()
            descriptor["addr"] = "127.0.0.1:1"
            (world.state / "daemon.json").write_text(json.dumps(descriptor))
            with mock.patch.object(li, "http_request") as request:
                world.stop_daemon()
                request.assert_not_called()
            self.assertFalse(li.pid_alive(pid))

    def test_a_health_response_is_not_authority_to_send_shutdown(self):
        with li.World("A", li.Context(self.base)) as world:
            child = world.daemon = mock.Mock(pid=123, **{"poll.return_value": None})
            desc = {"pid": child.pid, "addr": "127.0.0.1:1", "token": "fixture"}
            with mock.patch.object(world, "descriptor", return_value=desc), \
                    mock.patch.object(li, "http_request", return_value=(200, {"ok": True})) as request:
                self.assertTrue(world._daemon_ready())
                world.stop_daemon()
                self.assertEqual([call.args[0] for call in request.call_args_list], ["GET"])
                child.stop.assert_called_once()

    def slow(self, name, body):
        program = self.base / name
        program.write_text(f"#!{sys.executable}\nimport os, signal, subprocess, sys, time\n{body}")
        program.chmod(0o700)

    def test_a_child_slow_to_stop_and_a_killed_one_are_both_cleaned_up(self):
        self.slow("sense-imessage", "signal.signal(signal.SIGTERM, lambda *_: (time.sleep(0.5), sys.exit()))\n"
                                    "print('ready', flush=True)\ntime.sleep(20)\n")
        for kill in (False, True):
            with self.subTest(kill=kill):
                with li.World("A", li.Context(self.base)) as world:
                    child = world._spawn("sense-imessage", [])
                    log = world.logs / "sense-imessage.log"
                    self.assertTrue(li.wait_until(lambda: "ready" in log.read_text(), 10))
                    if kill:
                        child.kill()
                        self.assertEqual(child.wait(5), -signal.SIGKILL)
                self.assertFalse(li.pid_alive(child.pid))
                self.assertFalse(world.root.exists())

    def test_a_process_that_left_the_group_cannot_keep_the_folder(self):
        # It goes on making files in the world for two seconds after everything else stopped.
        writer = ("import os, sys, time\nend = time.time() + 2\n"
                  "os.mkdir(sys.argv[1])\nos.chdir(sys.argv[1])\n"
                  "while time.time() < end:\n    open(str(time.time()), 'w').close()\n")
        self.slow("sense-imessage", f"subprocess.Popen([sys.executable, '-c', {writer!r}, "
                                    "os.environ['HOME'] + '/busy'], start_new_session=True)\n"
                                    "print('ready', flush=True)\ntime.sleep(20)\n")
        with li.World("A", li.Context(self.base)) as world:
            world._spawn("sense-imessage", [])
            self.assertTrue(li.wait_until((world.home / "busy").exists, 10))
        self.assertFalse(world.root.exists())
        self.assertFalse(list(self.base.glob("ouro-lived-in-removing-*")))

    def test_files_that_cannot_be_removed_stay_where_the_output_says(self):
        root = self.base / "fresh"
        root.mkdir()
        with contextlib.ExitStack() as handles:
            handles.callback(os.chdir, Path.cwd())
            files = agent_run._Files(root, handles)
            files.mkdir(Path("logs"))
            with mock.patch.object(agent_run.shutil, "rmtree", side_effect=OSError("busy")), \
                    mock.patch.object(agent_run.time, "monotonic", side_effect=[0, 5]), \
                    self.assertRaisesRegex(OSError, f"could not remove {root}: busy"):
                files.remove()
        self.assertTrue((root / "logs").is_dir())
        self.assertFalse(list(self.base.glob("ouro-lived-in-removing-*")))

    def test_trouble_tidying_up_does_not_replace_the_verdict(self):
        def judged(passed):
            def scenario(ctx):
                with li.World("A", ctx) as w:
                    pass
                w.home.rename(w.root / "moved")
                result = li.ScenarioResult("A", "Synthetic")
                result.check("reply", passed, "synthetic")
                return result
            return scenario

        for passed in (True, False):
            with self.subTest(passed=passed), mock.patch.dict(li.SCENARIOS, A=judged(passed)), \
                    mock.patch.object(li, "log") as logged:
                result = li.run_one("A", li.Context(self.base))
                self.assertEqual((result.passed, result.error), (passed, None))
                self.assertEqual([c.name for c in result.checks], ["reply"])
                self.assertTrue(any("could not tidy up" in c.args[0] for c in logged.call_args_list))

    def test_an_earlier_artifact_directory_is_never_replaced(self):
        out = self.base / "out"
        (out / "A").mkdir(parents=True)
        (out / "A/previous").write_text("earlier result")
        with li.World("A", li.Context(self.base, artifacts_dir=out)) as w:
            (w.root / "link").symlink_to(self.earlier, target_is_directory=True)
        self.assertFalse(w.root.exists())
        self.assertEqual((self.earlier / "note").read_text(), "unrelated")
        self.assertEqual((out / "A/previous").read_text(), "earlier result")
        self.assertTrue(any(out.glob("*/artifacts.json")))

    def test_failed_verdict_keeps_the_evidence_and_reports_where(self):
        # J and L open their worlds through `_train_world`.
        for world in (li.World, li._train_world):
            roots = []

            def failed(ctx):
                with world("A", ctx) as w:
                    roots.append(w.root)
                result = li.ScenarioResult("A", "Synthetic failure")
                result.check("reply", False, "no reply")
                return result

            err = io.StringIO()
            with self.subTest(world=world.__name__), mock.patch.dict(li.SCENARIOS, A=failed), \
                    contextlib.redirect_stderr(err):
                result = li.run_one("A", li.Context(self.base))
                self.assertFalse(result.passed)
                self.assertIsNone(result.error)
                self.assertIn(str(roots[0]), err.getvalue())
                self.assertTrue((roots[0] / "artifacts.json").is_file())

    def desk(self, daemon, wait=0.05):
        """`fetch_desk` with `daemon` in place of `World.start_daemon`: the Desk it got, the
        lines it logged and the worlds it left."""
        ctx = li.Context(self.base)
        with mock.patch.object(li.World, "start_daemon", daemon), \
                mock.patch.object(li, "DESK_FETCH_SECONDS", wait), \
                mock.patch.object(li, "why_no_desk", return_value="No answer."), \
                mock.patch.object(li, "log") as logged:
            why = li.fetch_desk(ctx, self.base / "kept")
        return why, ctx.desk, [c.args[0] for c in logged.call_args_list], \
            sorted(self.base.glob("ouro-lived-in-desk-*"))

    def test_a_daemon_that_will_not_start_is_left_to_the_scenarios(self):
        def broken(world, timeout):
            raise li.HarnessError("ouro-v2 exited during startup:\nlog tail")

        why, desk, lines, [root] = self.desk(broken)
        self.assertEqual((why, desk), (None, None))
        self.assertIn("ouro-v2 exited during startup:", lines[-1])
        self.assertTrue(any(str(root) in line for line in lines))

    def test_a_desk_that_never_comes_keeps_each_world_that_waited(self):
        why, desk, _, roots = self.desk(lambda world, timeout: None)
        self.assertIn("could not download Desk", why)
        self.assertIsNone(desk)
        self.assertEqual(len(roots), li.DESK_FETCH_TRIES)

    def busy(self):
        """Every world tidies up, then says it could not."""
        finish = li.World.finish

        def fails(world, *args):
            finish(world, *args)
            raise RuntimeError("busy")

        return mock.patch.object(li.World, "finish", fails)

    def test_trouble_tidying_up_does_not_lose_a_desk_that_came(self):
        def comes(world, timeout):
            release = world.home / li.DESK_CACHE / "abc123/desk"
            release.mkdir(parents=True)
            (release / ".ouro-desk.json").write_text("{}")

        with self.busy():
            why, desk, lines, _ = self.desk(comes, 5)
        self.assertEqual((why, desk), (None, self.base / "kept"))
        self.assertIn("busy", lines[-1])

    def test_trouble_tidying_up_does_not_replace_what_went_wrong(self):
        with self.busy(), \
                mock.patch.object(li, "log") as logged, \
                self.assertRaisesRegex(li.HarnessError, "no reply"):
            with li.World("A", li.Context(self.base)):
                raise li.HarnessError("no reply")
        self.assertIn("could not tidy up: RuntimeError: busy", logged.call_args[0][0])

    def test_a_process_that_will_not_stop_does_not_keep_the_folder(self):
        code = ("import subprocess, sys, agent_run\n"
                "real = agent_run._Group.stop\n"
                "def stop(self):\n"
                "    real(self)\n"
                "    raise subprocess.TimeoutExpired(self.child.args, 5)\n"
                "agent_run._Group.stop = stop\n"
                "sys.argv = ['agent_run.py', *sys.argv[1:]]\n"
                "with agent_run.Connection(int(sys.argv[1])) as channel:\n"
                "    agent_run._serve(channel, int(sys.argv[2]))\n")
        ours, theirs = agent_run.socket.socketpair()
        with ours, theirs:
            owner = subprocess.Popen(
                [sys.executable, "-B", "-c", code, str(theirs.fileno()), str(os.getpid())],
                pass_fds=[theirs.fileno()], cwd=Path(__file__).parent,
                stderr=subprocess.PIPE, text=True)
            theirs.close()
            with agent_run.Connection(ours.detach()) as pipe:
                pipe.send(("start", "stuck", "a.ouro", li.MAX_SOCKET_PATH_BYTES, False))
                root = pipe.recv()
                pipe.send(("mkdir", Path("logs")))
                self.assertIsNone(pipe.recv())
                pipe.send(("spawn", ["/bin/sleep", "20"], {}, root / "logs/sleep.log"))
                pid = pipe.recv()[1]
            err = owner.communicate(timeout=30)[1]
        self.assertNotEqual(owner.returncode, 0)
        self.assertIn("TimeoutExpired", err)
        self.assertFalse(li.pid_alive(pid))
        self.assertFalse(root.exists())

    def test_a_failed_warm_up_is_recorded_and_the_run_goes_on(self):
        problem = li.HarnessError("sense-imessage never connected:\nlog tail")
        with mock.patch.object(li.World, "start_daemon"), \
                mock.patch.object(li.World, "start_sense", side_effect=problem), \
                mock.patch.object(li, "log") as logged:
            seconds = li.warm_up(li.Context(self.base))
        self.assertEqual(set(seconds), {"ouro-v2", "error"})
        self.assertEqual(seconds["error"], "sense-imessage never connected:")
        self.assertIn("; sense-imessage never connected:", logged.call_args[0][0])
        self.assertIn(str(self.base), logged.call_args_list[0][0][0])
        with mock.patch.object(li.World, "start_daemon", side_effect=PermissionError("not executable")), \
                mock.patch.object(li, "log") as logged:
            seconds = li.warm_up(li.Context(self.base))
        self.assertEqual(seconds, {"error": "PermissionError: not executable"})
        self.assertEqual(logged.call_args[0][0],
                         "first starts: none; PermissionError: not executable")
