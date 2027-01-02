#!/usr/bin/env python3
"""What counts as a release built ahead, what is written in it, and which queued build a Mac makes one for."""

import os
import re
import shlex
import subprocess
import tempfile
import time
import unittest
from unittest import mock

import release_ahead as r

HERE = os.path.dirname(os.path.abspath(__file__))
QUEUE_RUN, MAC_RUN = 700, 800
VERSION = "v2-2.0.99"


def record(name, commit, version=VERSION, dirty="false", room=84, history=None):
    named = "" if name == "ouro-v2" else name + ":"
    return f"\x1eouro-v2-build:{named}{commit}|||{dirty}|{version}||{history or commit}|{',' * room}\x1e".encode()


class Git(unittest.TestCase):
    """A clone of a main with four commits, the first released. Each changes a program but the last, which changes a document."""

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.origin, clone = os.path.join(self.dir.name, "origin"), os.path.join(self.dir.name, "clone")
        subprocess.run(["git", "init", "-q", "-b", "main", self.origin], check=True)
        self.commits = [self.commit(f"engine/crates/{n}.rs") for n in "abc"] + [self.commit("docs/d.md")]
        self.git("tag", r.numbers.COUNTS_FROM, self.commits[0])
        subprocess.run(["git", "clone", "-q", self.origin, clone], check=True, capture_output=True)
        before = os.getcwd()
        self.addCleanup(os.chdir, before)
        os.chdir(clone)

    def git(self, *command):
        return subprocess.run(["git", "-C", self.origin, "-c", "user.name=t", "-c", "user.email=t@t", *command], check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, path):
        os.makedirs(os.path.dirname(os.path.join(self.origin, path)), exist_ok=True)
        with open(os.path.join(self.origin, path), "a") as file:
            file.write("a change\n")
        self.git("add", ".")
        self.git("commit", "-q", "-m", path)
        return self.git("rev-parse", "HEAD")


class Find(Git):
    def setUp(self):
        super().setUp()
        self.queue = {}  # commit: how the queue's own run of it ended, None while it's going
        self.macs = {}  # commit: the same for both Macs
        self.mac_run = {"id": MAC_RUN, "path": f".github/workflows/{r.MACS}", "event": "workflow_dispatch", "head_branch": "main",
                        "head_sha": self.commits[0], "repository": {"id": 1}, "head_repository": {"id": 1}}
        self.passed_at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        self.sleeps = 0

    def api(self, path):
        if path.startswith("actions/workflows/"):
            commit = re.search(r"head_sha=(\w+)", path)[1]
            if commit not in self.queue:
                return {"workflow_runs": []}
            ended = self.queue[commit]
            return {"workflow_runs": [{"id": QUEUE_RUN, "head_sha": commit, "event": "merge_group", "conclusion": ended, "status": "completed" if ended else "in_progress"}]}
        if path.startswith("actions/artifacts"):
            name, commit = re.search(r"name=(ahead-\S+)-(\w{40})&", path).groups()
            there = self.macs.get(commit) == "success"
            return {"artifacts": [{"name": name, "expired": False, "workflow_run": {"id": MAC_RUN}}] if there else []}
        if path.startswith("actions/runs/"):
            return self.mac_run
        commit = path.split("/")[1]
        ended = self.macs.get(commit, "none")
        return {"check_runs": [] if ended == "none" else [{"external_id": "4:5", "conclusion": ended and "success", "completed_at": self.passed_at}]}

    def find(self, alive=True, then=lambda: None):
        fetched = []

        def sleep(_):
            self.sleeps += 1
            self.assertLess(self.sleeps, 5, "it waits for nothing")
            then()
        with mock.patch.object(r, "api", self.api), mock.patch.object(r, "fetch", lambda run, name, folder: fetched.append((run, name))), \
                mock.patch.object(r, "alive", lambda check: alive), mock.patch.object(r.time, "sleep", sleep):
            commit, whole = r.find("HEAD", "to")
        if commit:
            macs = [(MAC_RUN, f"ahead-apple-darwin-{commit}")]
            self.assertEqual(sorted(fetched), sorted([(QUEUE_RUN, f"ahead-{t}-{commit}") for t in r.OTHER_TARGETS] + macs))
        else:
            self.assertEqual(fetched, [])
        return commit and self.commits.index(commit), whole

    def built(self, *places):
        for place in places:
            self.queue[self.commits[place]] = self.macs[self.commits[place]] = "success"

    def test_a_landed_commit_after_the_last_change_to_the_programs_has_the_same_release(self):
        self.built(2)
        self.assertEqual(self.find(), (2, True))

    def test_the_newest_goes(self):
        self.built(1, 2)
        self.assertEqual(self.find(), (2, True))

    def test_one_with_other_programs_isnt_this_pushs_to_release(self):
        self.built(1)  # it may have failed the tests that the next one, its fix, passed
        self.assertEqual(self.find(), (None, False))

    def test_nothing_was_built_ahead(self):
        self.assertEqual(self.find(), (None, False))
        self.queue[self.commits[2]] = "success"
        self.assertEqual(self.find(), (None, False))  # no Mac

    def test_a_queue_run_that_failed_counts_for_nothing(self):
        self.built(2)
        self.queue[self.commits[2]] = "failure"
        self.assertEqual(self.find(), (None, False))

    def test_everything_is_released_already(self):
        self.git("tag", "v2-2.0.68", self.commits[2])
        self.assertEqual(self.find(), (None, True))
        self.git("tag", "v2-2.0.69", self.commits[3])
        self.assertEqual(self.find(), (None, True))

    def test_a_change_since_the_last_release_isnt_called_released(self):
        self.git("tag", "v2-2.0.67", self.commits[1])
        self.assertEqual(self.find(), (None, False))

    def test_it_waits_for_what_is_still_going(self):
        for going in self.queue, self.macs:
            with self.subTest("the queue" if going is self.queue else "the Macs"):
                self.sleeps = 0
                self.built(2)
                going[self.commits[2]] = None
                self.assertEqual(self.find(then=lambda: self.built(2)), (2, True))
                self.assertEqual(self.sleeps, 1)

    def test_it_doesnt_wait_for_a_mac_that_died_or_never_handed_over(self):
        self.built(2)
        self.macs[self.commits[2]] = None
        self.assertEqual(self.find(alive=False), (None, False))
        real, self.passed_at = self.api, "2026-12-30T00:00:00Z"
        self.macs[self.commits[2]] = "success"
        self.api = lambda path: {"artifacts": []} if path.startswith("actions/artifacts") else real(path)
        self.assertEqual(self.find(), (None, False))

    def test_it_doesnt_wait_for_ever(self):
        self.built(2)
        self.macs[self.commits[2]] = None
        clock = iter(range(0, 10**6, r.PATIENCE * 60 // 2))
        with mock.patch.object(r.time, "monotonic", lambda: next(clock)):
            self.assertEqual(self.find(), (None, False))
        self.assertGreater(self.sleeps, 0)

    def test_a_mac_that_built_it_without_a_check_it_adds_doesnt_count(self):
        self.commits.append(self.commit("engine/tools/release_ahead_macos.sh"))
        subprocess.run(["git", "pull", "-q"], check=True)
        self.built(4)
        self.passed_at = "2026-12-30T00:00:00Z"
        self.assertEqual(self.find(), (None, False))
        self.mac_run["head_sha"] = self.commits[4]
        self.assertEqual(self.find(), (4, True))

    def test_only_mains_own_workflow_can_hand_over_a_mac_build(self):
        self.git("checkout", "-q", "-b", "branch")
        elsewhere = self.commit("engine/crates/x.rs")
        subprocess.run(["git", "fetch", "-q"], check=True)
        for what, value in {"path": ".github/workflows/mine.yml", "event": "push", "head_branch": "branch", "head_sha": elsewhere, "head_repository": {"id": 2}}.items():
            with self.subTest(what):
                self.built(2)
                self.passed_at = "2026-12-30T00:00:00Z"
                was, self.mac_run[what] = self.mac_run[what], value
                self.assertEqual(self.find(), (None, False))
                self.mac_run[what] = was

    def test_a_mac_without_the_current_startup_verifier_is_not_reused(self):
        self.commits.append(self.commit("engine/tools/package-release.py"))
        subprocess.run(["git", "pull", "-q"], check=True)
        self.built(4)
        self.passed_at = "2026-12-30T00:00:00Z"
        self.assertEqual(self.find(), (None, False))
        self.mac_run["head_sha"] = self.commits[4]
        self.assertEqual(self.find(), (4, True))


class Stamp(Git):
    def setUp(self):
        super().setUp()
        self.commit_, self.main = self.commits[2], self.commits[3]

    def stamped(self, name, *records):
        with open("program", "wb") as file:
            file.write(b"before" + b"middle".join(records) + b"after")
        r.stamp("program", name, self.commit_, self.main, VERSION)
        with open("program", "rb") as file:
            return file.read()

    def test_it_says_the_commit_is_on_main_and_moves_nothing(self):
        for name, named in ("ouro-v2", ""), ("sense-ahp", "sense-ahp:"):
            before = record(name, self.commit_, history=f"{self.commit_},{self.commits[1]}")
            after = self.stamped(name, before)
            said = f"\x1eouro-v2-build:{named}{self.commit_}|{self.main}|true|false|{VERSION}|{self.commit_}|{self.commit_},{self.commits[1]}|\x1e"
            self.assertEqual(after, b"before" + said.encode() + b"after")
            self.assertEqual(len(after), len(b"before" + before + b"after"))

    def test_anything_but_one_clean_build_of_this_commit_is_refused(self):
        right = record("ouro-v2", self.commit_)
        for why, records in {
            "another commit": [record("ouro-v2", self.commits[1])],
            "another version": [record("ouro-v2", self.commit_, version="v2-2.0.98")],
            "changed files": [record("ouro-v2", self.commit_, dirty="true")],
            "another program": [record("sense-ahp", self.commit_)],
            "no room": [record("ouro-v2", self.commit_, room=0)],
            "none": [b""],
            "two": [right, right],
            "a second place that says it": [right, f"|||false|{VERSION}||".encode()],
        }.items():
            with self.subTest(why), self.assertRaises(SystemExit):
                self.stamped("ouro-v2", *records)

    def folder(self):
        os.makedirs("engine/crates/ouro-core", exist_ok=True)
        with open("engine/crates/ouro-core/release-binaries.txt", "w") as file:
            file.write("ouro-v2 sense-ahp\n")
        for target in (*r.OTHER_TARGETS, *r.MAC_TARGETS):
            os.makedirs(os.path.join("to", target), exist_ok=True)
            for name in "ouro-v2", "sense-ahp":
                with open(os.path.join("to", target, name + (".exe" if "windows" in target else "")), "wb") as file:
                    file.write(record(name, self.commit_))
        return "to"

    def test_every_program_of_every_target(self):
        r.stamp_all(self.folder(), self.commit_, self.main, VERSION)
        for folder, _, names in os.walk("to"):
            for name in names:
                with open(os.path.join(folder, name), "rb") as file:
                    self.assertIn(b"|true|", file.read())

    def test_a_program_too_many_or_too_few_is_refused(self):
        with open(os.path.join(self.folder(), r.MAC_TARGETS[0], "extra"), "w"):
            pass
        with self.assertRaises(SystemExit):
            r.stamp_all("to", self.commit_, self.main, VERSION)

    def test_a_folder_too_many_or_too_few_is_refused(self):
        os.mkdir(os.path.join(self.folder(), "extra"))
        with self.assertRaises(SystemExit):
            r.stamp_all("to", self.commit_, self.main, VERSION)
        os.rename("to/extra", "extra")
        os.rename(os.path.join("to", r.MAC_TARGETS[1]), "elsewhere")
        with self.assertRaises(SystemExit):
            r.stamp_all("to", self.commit_, self.main, VERSION)

    def test_nothing_says_main_has_a_commit_it_doesnt(self):
        self.git("checkout", "-q", "-b", "branch")
        elsewhere = self.commit("engine/crates/x.rs")
        subprocess.run(["git", "fetch", "-q"], check=True)
        with self.assertRaises(SystemExit):
            r.stamp_all(self.folder(), elsewhere, self.main, VERSION)


class Order(unittest.TestCase):
    def order(self, text):
        """main, and then a queue from its front. `.` new programs, `=` the same as ahead, `t` new and a Mac tests it, `T` the same and a Mac tests it, `x` can't land."""
        with mock.patch.object(r.queue, "LANDS", 5):
            return r.order([{"new": False, "tested": True, "out": False}] + [{"new": c in ".tx", "tested": c in "tT", "out": c == "x"} for c in text])

    def test_what_a_mac_tests_goes_first(self):
        self.assertEqual(self.order("..t...."), [3, 5, 1, 2, 4, 6, 7])
        self.assertEqual(self.order(".=T.")[0], 1)  # the third lands with the first's programs

    def test_without_one_the_furthest_that_can_land_at_once_does(self):
        self.assertEqual(self.order("......."), [5, 1, 2, 3, 4, 6, 7])

    def test_what_cant_land_or_brings_nothing_is_left(self):
        self.assertEqual(self.order("..=x="), [2, 1])
        self.assertEqual(self.order("==="), [])
        self.assertEqual(self.order(""), [])


class Round(unittest.TestCase):
    """One Mac's next commit, with the queue and the build made up."""

    def round(self, builds, results, tried=(), elsewhere=(), otherwise=(), idle=0, first=(), left=60):
        self.said, self.asked, self.tried = [], [], set(tried)

        def build(commit, *_):
            self.asked.append(commit)
            result = results[commit]
            if isinstance(result, Exception):
                raise result
            return result, "scenario K" if result == r.SAYS[r.GATE] else ""

        def post(commit, name, status, conclusion=None, title="", summary="", job=None, check=None, piece=""):
            self.assertEqual(piece, ":5")
            self.said.append((commit, conclusion or status))
            self.why, self.title = summary, title
            return 1
        queued = [{"commit": "main", "new": False, "tested": False, "out": False}] + [{"commit": c, "new": True, "tested": False, "out": False} for c in builds]
        elsewhere = set(elsewhere)

        def begun_before(commit, _):
            if commit in first:
                elsewhere.add(commit)  # from now on the other Mac's check is seen
            return commit in first
        with mock.patch.multiple(r, read=lambda: queued, build=build, begun_before=begun_before, from_a_mac=lambda commit: (1, True) if commit in elsewhere else None), \
                mock.patch.multiple(r.queue, post=post, this_job=lambda: 5), mock.patch.object(r.numbers, "version", lambda commit: "v2-2.0.99"), \
                mock.patch.object(r, "same_way", lambda one, other: other not in otherwise), mock.patch.dict(os.environ, GITHUB_SHA="mine", LAST_START=str(int(time.time()) + left)), \
                tempfile.TemporaryDirectory() as folder:
            return r.round_(os.path.join(folder, "to"), idle, self.tried)

    def test_it_builds_until_one_passes(self):
        self.assertEqual(self.round("abc", {"c": r.SAYS[r.COMPILE], "a": None, "b": r.BUILT}), "b")
        self.assertEqual(self.asked, ["c", "a", "b"])
        self.assertEqual(self.said, [("c", "in_progress"), ("c", "neutral"), ("a", "in_progress"), ("a", "cancelled"), ("b", "in_progress"), ("b", "success")])

    def test_of_two_macs_that_took_the_same_commit_the_later_one_takes_another(self):
        self.assertEqual(self.round("abc", {"a": r.BUILT}, first="c"), "a")
        self.assertEqual(self.asked, ["a"])
        self.assertEqual(self.said[:2], [("c", "in_progress"), ("c", "cancelled")])
        self.assertEqual(self.tried, {"a"})  # c may be tried here once the other Mac has failed

    def test_it_leaves_what_was_tried_here_or_built_elsewhere(self):
        self.assertEqual(self.round("abc", {"b": r.BUILT}, tried="c", elsewhere="a"), "b")
        self.assertIsNone(self.round("abc", {}, tried="cb", elsewhere="a"))
        self.assertEqual(self.said, [])

    def test_a_mac_whose_time_is_nearly_up_leaves_the_next_build_to_another(self):
        """It was stopped halfway, and until then no other Mac took that commit (2 January 2027, #6473)."""
        self.assertIsNone(self.round("a", {"a": r.BUILT}, left=-1))
        self.assertEqual((self.asked, self.said), ([], []))

    def test_what_is_built_in_another_way_is_left_to_a_mac_that_knows_it(self):
        self.assertEqual(self.round("ab", {"a": r.BUILT}, otherwise="b"), "a")
        self.assertIsNone(self.round("ab", {}, otherwise=["main"]))
        self.assertEqual(self.asked, [])

    def test_a_build_that_breaks_the_tool_isnt_left_looking_as_if_it_still_goes(self):
        with self.assertRaises(OSError):
            self.round("a", {"a": OSError("no room")})
        self.assertEqual(self.said, [("a", "in_progress"), ("a", "neutral")])
        self.assertIn("a", self.tried)
        self.assertIn("no room", self.why)  # the run's log can't be read for hours

    def test_a_failed_gate_and_a_broken_mac_say_different_things(self):
        self.assertIsNone(self.round("a", {"a": r.SAYS[r.GATE]}))
        self.assertEqual((self.title, self.why), ("The release gate failed, so this one is built after it lands", "scenario K"))
        with open(os.path.join(HERE, "release_ahead_macos.sh")) as file:
            script = file.read()
        self.assertRegex(script, rf"(?m)run_lived_in\.py .*\|\| exit {r.GATE}$")
        self.assertRegex(script, rf"(?m)cargo build .*\|\| exit {r.COMPILE}$")
        self.assertEqual(re.findall(r"[AI]\w+=(\S+-apple-darwin)", script), list(r.MAC_TARGETS))

    def test_what_the_build_script_ends_with_is_what_is_said(self):
        for code, said in (r.GATE, ("The release gate failed", "K failed")), (r.COMPILE, ("cargo build failed", "")), (1, ("The Mac's script ended with 1", "")):
            going = mock.Mock(returncode=code, poll=lambda code=code: code)
            with mock.patch.multiple(r, make_room=lambda *_: "/Users/b", end_all=lambda *_: None, sudo=lambda *_, **__: None, gate_said=lambda user, home: "K failed"), \
                    mock.patch.object(r.subprocess, "Popen", lambda *_, **__: going):
                self.assertEqual(r.build("c", "v2-2.0.99", "to", 1), said)

    def test_only_plain_programs_of_both_kinds_are_taken(self):
        with tempfile.TemporaryDirectory() as folder:
            for kind in r.MAC_TARGETS:
                self.assertFalse(r.plain(folder))  # a kind is missing
                os.mkdir(os.path.join(folder, kind))
                with open(os.path.join(folder, kind, "ouro-v2"), "w"):
                    pass
            self.assertTrue(r.plain(folder))
            inside, kind = os.path.join(folder, kind, "link"), os.path.join(folder, kind)
            os.symlink("/etc/hosts", inside)
            self.assertFalse(r.plain(folder))
            os.remove(inside)
            os.mkdir(inside)
            self.assertFalse(r.plain(folder))
            os.rmdir(inside)
            os.rename(kind, folder + "-elsewhere")
            self.addCleanup(r.shutil.rmtree, folder + "-elsewhere")
            os.symlink(folder + "-elsewhere", kind)
            self.assertFalse(r.plain(folder))

    def test_what_the_gate_left_is_read_only_when_its_a_plain_file(self):
        run = subprocess.run
        with tempfile.TemporaryDirectory() as home, mock.patch.object(r.subprocess, "run", lambda command, **more: run(command[4:], timeout=20, **more)):
            self.assertEqual(r.gate_said("me", home), "")
            os.mkfifo(os.path.join(home, "gate.md"))
            self.assertEqual(r.gate_said("me", home), "")
            os.remove(os.path.join(home, "gate.md"))
            with open(os.path.join(home, "gate.md"), "wb") as file:
                file.write(b"K failed \xff\0" + b"x" * 30000)
            self.assertTrue(r.gate_said("me", home).startswith("K failed \ufffdxxx"))
            self.assertLess(len(r.gate_said("me", home)), 20001)

    def test_nothing_is_handed_over_unless_the_gate_and_both_builds_pass(self):
        """The whole script, with stand-ins for what it starts. The gate runs in the background and ends last here."""
        programs = {"cargo": '''while [ "$1" != --target ]; do shift; done
[ "$2" != "${BREAKS:-}" ] || exit 101
mkdir -p "target/$2/release"; printf '#!/bin/bash\\necho "{\\\\"tool\\\\":\\\\"ouro-v2\\\\"}"; exit\\n' > "target/$2/release/ouro-v2"; cat "$OURO_V2_CHANGES" >> "target/$2/release/ouro-v2"; chmod +x "target/$2/release/ouro-v2"''',
                    "rustup": "", "codesign": "", "file": "echo Mach-O ${KIND:-x86_64}"}
        for breaks, code in ({}, 0), ({"GATE": "1"}, r.GATE), ({"BREAKS": r.MAC_TARGETS[0]}, r.COMPILE), ({"BREAKS": r.MAC_TARGETS[1]}, r.COMPILE), ({"KIND": "arm64"}, 1), ({"NOTES": "{}"}, 1):
            with self.subTest(breaks), tempfile.TemporaryDirectory() as home:
                for path, text in {**{f"bin/{name}": f"#!/bin/bash\n{text}\n" for name, text in programs.items()}, "engine/crates/ouro-core/release-binaries.txt": "ouro-v2\n", "engine/tools/package-release.py": "",
                                   "engine/tools/release_changes.py": "import os, sys\nopen(sys.argv[2], 'w').write(os.environ.get('NOTES', '\"version\": \"%s\"' % sys.argv[1]))\n",
                                   "engine/tools/lived-in/run_lived_in.py": "import os, sys, time\ntime.sleep(0.5)\nsys.exit(int(os.environ.get('GATE', '0')))\n"}.items():
                    os.makedirs(os.path.dirname(os.path.join(home, path)), exist_ok=True)
                    with open(os.path.join(home, path), "w") as file:
                        file.write(text)
                    os.chmod(os.path.join(home, path), 0o755)
                for command in ("init", "-q"), ("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"):
                    subprocess.run(["git", *command], cwd=home, check=True)
                env = {**os.environ, "HOME": home, "PATH": os.path.join(home, "bin") + ":" + os.environ["PATH"], "OURO_V2_VERSION": VERSION, **breaks}
                ran = subprocess.run(["bash", os.path.join(HERE, "release_ahead_macos.sh"), os.path.join(home, "to")], cwd=home, env=env, capture_output=True, text=True)
                self.assertEqual(ran.returncode, code, ran.stderr)
                self.assertEqual(os.path.isdir(os.path.join(home, "to")), code == 0)

    def test_the_script_passes_its_codes_on(self):
        for script in f"(cd /; false || exit {r.COMPILE})", f"if true; then false || exit {r.GATE}; fi":
            self.assertIn(subprocess.run(["/bin/bash", "-c", f"set -euo pipefail; {script}; echo no"]).returncode, r.SAYS)

    def test_a_mac_that_got_no_cache_builds_all_the_same(self):
        """GitHub drops a cache when there are too many, and then a new Mac has none of main's libraries."""
        with tempfile.TemporaryDirectory() as home, tempfile.TemporaryDirectory() as temp:
            os.makedirs(os.path.join(temp, "main-target"))

            def sudo(*command, check=True):
                if command[0] == "cp":
                    self.assertTrue(os.path.exists(command[-2]), command[-2])
            with mock.patch.object(r, "sudo", sudo), mock.patch.object(r, "git"), mock.patch.dict(os.environ, HOME=home, RUNNER_TEMP=temp):
                self.assertEqual(r.make_room("c", "builder1", 7001), "/Users/builder1")


class Alive(unittest.TestCase):
    """A check as GitHub gave it back on 1 January 2027, when the address we'd sent wasn't in it. With the job, which `round_` adds."""
    CHECK = {"details_url": "https://github.com/ourostack/ouroboros/runs/164444843786", "external_id": "53094615315:164413781188", "status": "in_progress", "conclusion": None, "completed_at": None}

    def going(self, job="in_progress", **check):
        said = {"actions/jobs/164413781188": {"status": job}}
        api = lambda path: {"artifacts": []} if path.startswith("actions/artifacts") else said[path] if path in said else {"check_runs": [{**self.CHECK, **check}]}
        with mock.patch.object(r, "api", api):
            return r.from_a_mac("c")

    def test_a_build_still_on_its_mac_is_waited_for(self):
        self.assertEqual(self.going(), ("53094615315:164413781188", False))

    def test_one_whose_mac_is_gone_isnt(self):
        self.assertIsNone(self.going(job="completed"))
        self.assertIsNone(self.going(external_id="53094615315"))  # from before the job was in it

    def test_the_first_of_two_goes_on(self):
        for theirs, job, conclusion, first in (4, "in_progress", None, True), (4, "completed", None, False), (4, "in_progress", "neutral", False), (6, "in_progress", None, False), (5, "in_progress", None, False):
            with self.subTest(theirs=theirs, job=job, conclusion=conclusion):
                api = lambda path: {"status": job} if path.startswith("actions/jobs/") else {"check_runs": [{**self.CHECK, "id": theirs, "conclusion": conclusion}]}
                with mock.patch.object(r, "api", api):
                    self.assertEqual(r.begun_before("c", 5), first)
        with mock.patch.object(r, "api", mock.Mock(side_effect=subprocess.CalledProcessError(1, "gh"))):
            self.assertFalse(r.begun_before("c", 5))

    def test_nor_is_one_that_failed(self):
        self.assertIsNone(self.going(conclusion="neutral"))


class Asking(unittest.TestCase):
    def test_a_mac_that_builds_in_another_way_than_main_does_now_isnt_counted(self):
        now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        runs = [{"id": n, "status": status, "run_started_at": now, "head_sha": sha} for n, status, sha in ((1, "queued", "old"), (2, "queued", "new"), (3, "completed", "new"))]
        fetched = []
        with mock.patch.object(r, "api", lambda _: {"workflow_runs": runs}), mock.patch.object(r.queue, "fetch", lambda *what: fetched.extend(what)), \
                mock.patch.object(r, "same_way", lambda one, main: one == "new" and main == "refs/remotes/origin/main"), mock.patch.object(r.numbers, "jobs", lambda _: []):
            self.assertEqual(r.at_it(), [2])
            self.assertEqual(r.at_it(before=2), [])
        self.assertLessEqual({"+refs/heads/main:refs/remotes/origin/main", "old", "new"}, set(fetched))


class Workflow(unittest.TestCase):
    @unittest.skipIf("-legacy" not in subprocess.run(["openssl", "pkcs12", "-help"], capture_output=True, text=True).stderr, "this openssl can't read what a Mac exports")
    def test_it_signs_with_our_own_certificate_and_not_with_apples(self):
        """Runs the workflow's own lines on a made-up file that holds the authority's certificate as well. The first landing that got
        as far as signing took that one, and Apple's rules refused it (1 January 2027)."""
        with open(os.path.join(HERE, "../../.github/workflows", r.RELEASE)) as file:
            lines = file.read().split("          from_p12() {", 1)[1].split("          sign() {", 1)[0]
        with tempfile.TemporaryDirectory() as temp:
            ssl = lambda *command: subprocess.run(["openssl", *command], check=True, capture_output=True, cwd=temp)
            for name in "authority", "ours":
                ssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{name}.key", "-out", f"{name}.pem", "-days", "2", "-subj", f"/CN={name}")
            with open(os.path.join(temp, "signing.password"), "w") as file:
                file.write("x")
            ssl("pkcs12", "-export", "-legacy", "-in", "ours.pem", "-inkey", "ours.key", "-certfile", "authority.pem", "-out", "signing.p12", "-passout", "pass:x")
            ran = subprocess.run(["bash", "-eo", "pipefail", "-c", "from_p12() {" + lines], env={**os.environ, "RUNNER_TEMP": temp}, capture_output=True, text=True)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            self.assertTrue(os.path.exists(os.path.join(temp, "signing.cert.2")), "the file has both")
            with open(os.path.join(temp, "signing.pem")) as file:
                signs_with = file.read()
            self.assertEqual(signs_with.count("BEGIN CERTIFICATE"), 1)
            self.assertIn("ours", subprocess.run(["openssl", "x509", "-noout", "-subject"], input=signs_with, check=True, capture_output=True, text=True).stdout)
            self.assertIn("BEGIN PRIVATE KEY", signs_with)

    def test_mains_libraries_are_compiled_where_a_build_ahead_has_them(self):
        """Cargo knows a compiled library by its source's folder. In any other folder each build ahead compiles all of them again, and
        nothing says so but its time (2 January 2027, #6473)."""
        places = []
        for workflow in r.RELEASE, r.MACS:
            with open(os.path.join(HERE, "../../.github/workflows", workflow)) as file:
                text = file.read()
            places += re.findall(r"apple-darwin, cargo: (\S+) }", text)
            places += re.findall(r"^ +(\S+)/registry\n(?:.*\n){2} +key: rust-v2-release-apple-darwin-", text, re.M)
            places += re.findall(r"CARGO_HOME=(\S+)\"", text)
        self.assertEqual(places, [r.LIBRARIES] * 4)

    def test_each_mac_knows_when_its_time_is_up_before_it_builds(self):
        """Without it every round fails. A second `steps:` in the job, which GitHub refuses, would leave it out as well."""
        with open(os.path.join(HERE, "../../.github/workflows", r.MACS)) as file:
            job = file.read().split("\n  ahead:\n")[1]
        self.assertEqual(job.count("\n    steps:\n"), 1)
        before = job.split("\n    steps:\n")[1].split("release_ahead.py\" round")[0]
        self.assertRegex(before, r'echo "LAST_START=.*>> "\$GITHUB_ENV"')

    def test_every_python_reads_the_folder_where_the_workflows_put_it(self):
        """Python 3.12.3 refuses a folder that comes after options, and newer ones don't. So it's the order that is checked, and then
        what this Python makes of it. It cost the first landing that had everything built ahead its release (1 January 2027)."""
        calls = []
        for workflow in r.RELEASE, r.MACS:
            with open(os.path.join(HERE, "../../.github/workflows", workflow)) as file:
                calls += re.findall(r"release_ahead\.py\"? ((?:changed|find|stamp|round|ask|first)\b.*)", file.read())
        calls = [re.sub(r"\$\(git [^)]*\)", "COMMIT", call).split(" | ")[0].rstrip(")") for call in calls]
        self.assertEqual({call.split()[0] for call in calls}, {"changed", "find", "stamp", "round", "ask", "first"})
        for call in map(shlex.split, calls):
            with self.subTest(call):
                options = call[2:] if call[1:] and not call[1].startswith("--") else call[1:]
                self.assertEqual([i % 2 == 0 for i in range(len(options))], [word.startswith("--") for word in options])
        stamp = next(call for call in map(shlex.split, calls) if call[0] == "stamp")
        with mock.patch.object(r, "stamp_all") as stamp_all, mock.patch.object(r.sys, "argv", ["release_ahead.py", *stamp]):
            r.main()
        stamp_all.assert_called_once_with("$RUNNER_TEMP/ahead", "$COMMIT", "COMMIT", "$VERSION")

    def test_the_queue_runs_the_program_the_way_the_landed_release_does(self):
        """Once a program needed a home folder to start, each release built ahead failed after its change had landed, and a Mac had to
        come for it again (2 January 2027, ourostack/.github#922). Both start it with nothing set but what they name."""
        with open(os.path.join(HERE, "../../.github/workflows", r.RELEASE)) as file:
            checks, release = (file.read() + "\n  end:\n").split("\n  check-binaries:\n")[1].split("\n  release:\n")
        bare = r'env -i (.*?) "(?:\./)?\$BIN" --version --json'
        self.assertEqual(len(re.findall(bare, release)), 1)  # written once, and both ways of releasing use it
        self.assertEqual((release.count("run: &what-they-are |"), release.split("\n  ahead:\n")[1].count("run: *what-they-are\n")), (1, 1))
        self.assertEqual(re.findall(bare, checks), re.findall(bare, release))

    def test_what_a_release_is_made_of_is_what_starts_one(self):
        with open(os.path.join(HERE, "../../.github/workflows", r.RELEASE)) as file:
            on_push = file.read().split("  push:\n")[1].split("  workflow_dispatch:")[0]
        self.assertEqual({p.removesuffix("/**") for p in re.findall(r'^ +- "(.+)"$', on_push, re.M)}, set(r.MADE_OF))

    def test_the_build_script_leaves_the_room_that_is_written_over(self):
        with open(os.path.join(HERE, "../build-commit.rs")) as file:
            room = re.search(r"let room = if tip.is_empty\(\) \{ ([\d +]+) \}", file.read())[1]
        self.assertEqual(sum(map(int, room.split("+"))), 84)


if __name__ == "__main__":
    unittest.main()
