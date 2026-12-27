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
import json, sys
from pathlib import Path
import run_lived_in as li

with li.World("A", li.Context(Path(sys.argv[1]), keep_artifacts="keep" in sys.argv)) as w:
    if "start" in sys.argv:
        w.start_daemon()
    desc = w.descriptor()
    print(json.dumps([str(w.root), [desc["pid"], desc["worker"]] if desc else []]), flush=True)
    sys.stdin.readline()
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
        for attr, link in (("root", False), ("bundle", False), ("root", True)):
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
        roots = []

        def failed(ctx):
            with li.World("A", ctx) as w:
                roots.append(w.root)
            result = li.ScenarioResult("A", "Synthetic failure")
            result.check("reply", False, "no reply")
            return result

        err = io.StringIO()
        with mock.patch.dict(li.SCENARIOS, A=failed), contextlib.redirect_stderr(err):
            result = li.run_one("A", li.Context(self.base))
        self.assertFalse(result.passed)
        self.assertIsNone(result.error)
        self.assertIn(str(roots[0]), err.getvalue())
        self.assertTrue((roots[0] / "artifacts.json").is_file())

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
