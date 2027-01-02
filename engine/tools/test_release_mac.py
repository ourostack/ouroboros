#!/usr/bin/env python3
"""What a release Mac takes, against a real git history and a made-up GitHub."""

import os
import re
import subprocess
import tempfile
import unittest
from unittest import mock

import release_mac as r

HERE, OTHER = 900, 901


def job(name, status="completed", conclusion="success"):
    return {"name": name, "status": status, "conclusion": conclusion if status == "completed" else None}


PASSED = [job(r.AHEAD), job("resolve release version"), job("build (x86_64-unknown-linux-gnu)"), job("container (amd64)")]


class Take(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        origin, clone = os.path.join(self.dir.name, "origin"), os.path.join(self.dir.name, "clone")
        self.git = lambda *a: subprocess.run(["git", "-C", origin, "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, capture_output=True, text=True).stdout.strip()
        subprocess.run(["git", "init", "-q", "-b", "main", origin], check=True)
        self.commits = [self.commit() for _ in range(4)]
        self.git("tag", r.COUNTS_FROM, self.commits[0])
        subprocess.run(["git", "clone", "-q", origin, clone], check=True, capture_output=True)
        before = os.getcwd()
        self.addCleanup(os.chdir, before)
        os.chdir(clone)
        sha = mock.patch.dict(os.environ, GITHUB_SHA=self.commits[1])
        sha.start()
        self.addCleanup(sha.stop)
        self.jobs = {}  # run: its jobs
        self.takes = {}  # commit: the runs whose Mac took it

    def commit(self):
        self.git("commit", "-q", "--allow-empty", "-m", "a change")
        return self.git("rev-parse", "HEAD")

    def take(self, pushes=None):
        """pushes: commits by index, oldest first. Each push's run is its place."""
        runs = [{"id": i, "head_sha": self.commits[i], "created_at": f"2026-12-30T10:0{i}:00Z"} for i in pushes or range(1, len(self.commits))]

        def api(path):
            if path.startswith("actions/workflows/"):
                return {"workflow_runs": runs}
            if path.startswith("actions/artifacts"):
                commit = path.split("mac-takes-")[1].split("&")[0]
                return {"artifacts": [{"workflow_run": {"id": i}} for i in self.takes.get(commit, [])]}
            return {"jobs": self.jobs.get(int(path.split("/")[2]), PASSED)}
        with mock.patch.object(r, "api", api):
            found = r.take(HERE)
        return found and self.commits.index(found[0])

    def test_the_newest_push_goes_whichever_push_asked(self):
        self.assertEqual(self.take(), 3)

    def test_nothing_is_built_once_the_newest_is_out(self):
        self.git("tag", "v2-2.0.69", self.commits[3])
        self.assertIsNone(self.take())

    def test_a_release_of_an_older_one_leaves_the_newer(self):
        self.git("tag", "v2-2.0.68", self.commits[2])
        self.assertEqual(self.take(), 3)

    def test_one_that_landed_after_this_job_was_checked_out_is_known(self):
        self.commits.append(self.commit())
        self.assertEqual(self.take(), 4)

    def test_what_another_mac_has_is_left_to_it(self):
        self.takes[self.commits[3]] = [OTHER]
        for mac in job(r.MAC, "in_progress"), job(r.MAC):
            with self.subTest(mac["status"]):
                self.jobs[OTHER] = [mac]
                self.assertIsNone(self.take())  # and nothing older, which would come out after it

    def test_a_mac_that_stopped_halfway_leaves_it_free(self):
        self.takes[self.commits[3]] = [OTHER]
        self.jobs[OTHER] = [job(r.MAC, conclusion="cancelled")]
        self.assertEqual(self.take(), 3)

    def test_one_whose_publishing_failed_is_free_again(self):
        self.takes[self.commits[3]] = [OTHER]
        self.jobs[OTHER] = [job(r.MAC), job(r.RELEASE, "in_progress")]
        self.assertIsNone(self.take())
        self.jobs[OTHER] = [job(r.MAC), job(r.RELEASE, conclusion="failure")]
        self.assertEqual(self.take(), 3)

    def test_one_that_changes_how_releases_are_made_waits_for_its_own_mac(self):
        os.makedirs(os.path.join(self.dir.name, "origin/.github/workflows"))
        with open(os.path.join(self.dir.name, "origin/.github/workflows", r.WORKFLOW), "w") as f:
            f.write("a new gate")
        self.git("add", "-A")
        self.commits.append(self.commit())
        self.assertEqual(self.take(), 3)
        with mock.patch.dict(os.environ, GITHUB_SHA=self.commits[4]):
            self.assertEqual(self.take(), 4)

    def test_this_runs_own_earlier_try_doesnt_count(self):
        self.takes[self.commits[3]] = [HERE]
        self.jobs[HERE] = [job(r.MAC, conclusion="failure")]
        self.assertEqual(self.take(), 3)

    def test_one_that_fails_lets_the_one_before_it_out(self):
        self.takes[self.commits[3]] = [OTHER]
        self.jobs[OTHER] = [job(r.MAC, conclusion="failure")]
        self.assertEqual(self.take(), 2)
        self.takes = {}
        for end in "failure", "cancelled", "skipped":
            with self.subTest(end):
                self.jobs = {3: [job(r.AHEAD, conclusion="failure"), job("build (x86_64-unknown-linux-gnu)", conclusion=end)]}
                self.assertEqual(self.take(), 2)

    def test_one_whose_other_builds_are_still_going_can_be_taken(self):
        self.jobs[3] = [job(r.AHEAD, conclusion="failure"), job("build (x86_64-unknown-linux-gnu)", "queued"), job(r.MAC, "in_progress")]
        self.assertEqual(self.take(), 3)

    def test_it_waits_to_hear_whether_the_newest_was_built_ahead(self):
        looking = [], [job(r.AHEAD, "in_progress")], [job(r.AHEAD)]
        published = [job(r.AHEAD), job(r.NUMBER, conclusion="skipped"), job("build (${{ matrix.target }})", conclusion="skipped")]
        for its in looking:
            for then, takes in (published, None), (PASSED, 3):
                self.jobs[3] = its
                with mock.patch.object(r.time, "sleep", lambda _: self.jobs.update({3: then})):
                    self.assertEqual(self.take(), takes)

    def test_it_doesnt_wait_for_ever_or_for_a_cancelled_one(self):
        self.jobs[3] = [job(r.AHEAD, "in_progress")]
        clock = iter(range(0, 10**6, 600))
        with mock.patch.object(r.time, "monotonic", lambda: next(clock)), mock.patch.object(r.time, "sleep"):
            self.assertEqual(self.take(), 2)  # this Mac has come, so it doesn't leave with nothing
        self.jobs[3] = [job(r.AHEAD, conclusion="cancelled"), job(r.NUMBER, conclusion="skipped"), job("build (${{ matrix.target }})", conclusion="skipped")]
        self.assertEqual(self.take(), 2)

    def test_versions_only_go_up_and_dont_depend_on_what_came_out_meanwhile(self):
        first = [r.version(c) for c in self.commits[1:]]
        self.assertEqual(first, ["v2-2.0.67", "v2-2.0.68", "v2-2.0.69"])
        self.git("tag", "v2-2.0.68", self.commits[2])
        r.run("git", "fetch", "-q", "--tags")
        self.assertEqual([r.version(c) for c in self.commits[1:]], first)

    def test_the_release_stops_waiting_once_a_newer_one_that_came_out_meanwhile_has_it(self):
        self.git("tag", "v2-2.0.69", self.commits[3])
        with mock.patch.object(r, "jobs", return_value=[job("check (x86_64-unknown-linux-gnu)", "queued")]):
            self.assertEqual(r.wait(3, 0, self.commits[2]), "v2-2.0.69")

    def test_the_release_waits_for_a_check_that_github_doesnt_list_yet(self):
        checks = ["check (x86_64-unknown-linux-gnu)", "check (aarch64-unknown-linux-gnu)", "check (x86_64-pc-windows-msvc)"]
        for missing in checks:
            there = [*PASSED, *(job(c) for c in checks if c != missing)]
            with self.subTest(missing), mock.patch.object(r, "jobs", return_value=there), self.assertRaises(SystemExit) as stopped:
                r.wait(3, 0)
            self.assertIn(missing, str(stopped.exception))
        with mock.patch.object(r, "jobs", return_value=[*PASSED, *map(job, checks)]):
            r.wait(3, 0)

    def test_the_release_waits_for_the_other_systems_and_stops_when_one_fails(self):
        going = [job("build (x86_64-unknown-linux-gnu)", "in_progress")]
        failed = [job("container (arm64)", conclusion="failure"), *going]
        with mock.patch.object(r, "jobs", side_effect=[[], going, [*PASSED, *map(job, r.CHECKS), job(r.MAC, "in_progress")]]) as asked, mock.patch.object(r.time, "sleep"):
            r.wait(3, 45)
        self.assertEqual(asked.call_count, 3)
        with mock.patch.object(r, "jobs", return_value=failed), self.assertRaisesRegex(SystemExit, "arm64"):
            r.wait(3, 45)


def clock(text):
    hours, minutes, seconds = map(int, text.split(":"))
    return hours * 3600 + minutes * 60 + seconds


# When each job got in line, began and ended on 2 January 2027 (UTC), by what GitHub says of these runs. Each `wait` gave up after 45
# minutes, with the Linux check in line for a machine.
LINUX, ARM, WINDOWS = r.CHECKS
REAL = {
    "88273e181 (waited for from run 53260761436)": ("07:25:20", "08:23:49", {
        r.NUMBER: ("06:59:07", "06:59:58", "07:00:05"),
        "container (amd64)": ("07:00:05", "07:32:42", "07:36:28"),
        "build (x86_64-unknown-linux-gnu)": ("07:00:05", "07:32:42", "07:39:03"),
        "build (x86_64-pc-windows-msvc, ouro-v2)": ("07:00:05", "07:02:20", "07:08:43"),
        WINDOWS: ("07:39:03", "07:40:49", "07:41:51"),
        ARM: ("07:39:03", "07:41:12", "07:41:43"),
        LINUX: ("07:39:03", "08:18:02", "08:23:49"),
    }),
    "5f687ed64 (waited for from run 53259502761)": ("07:40:10", "08:35:06", {
        r.NUMBER: ("07:10:19", "07:10:24", "07:10:32"),
        "container (amd64)": ("07:10:32", "07:43:15", "07:48:50"),
        "build (x86_64-unknown-linux-gnu)": ("07:10:32", "07:43:26", "07:48:29"),
        "build (x86_64-pc-windows-msvc, ouro-v2)": ("07:10:32", "07:10:36", "07:15:13"),
        WINDOWS: ("07:48:29", "07:48:37", "07:49:49"),
        ARM: ("07:48:29", "07:48:58", "07:49:18"),
        LINUX: ("07:48:29", "08:29:12", "08:35:06"),
    }),
}


class Wait(unittest.TestCase):
    """Against a clock that only sleeping moves."""

    def wait(self, begins, jobs_at, out=lambda now: None, commit=None):
        """(what it answers, when)."""
        now = [clock(begins)]
        with mock.patch.object(r.time, "monotonic", lambda: now[0]), mock.patch.object(r.time, "sleep", lambda s: now.__setitem__(0, now[0] + s)), \
                mock.patch.object(r, "jobs", lambda _: jobs_at(now[0])), mock.patch.object(r, "released", lambda _: out(now[0])), \
                mock.patch.object(r.subprocess, "run"):
            try:
                return r.wait(3, r.STILL, commit), now[0]
            finally:
                self.ended = now[0]

    @staticmethod
    def real(jobs, ends={}):
        def at(now):
            return [job(name, "queued" if now < clock(began) else "in_progress" if now < clock(ended) else "completed", ends.get(name, "success"))
                    for name, (listed, began, ended) in jobs.items() if now >= clock(listed)]
        return at

    def test_a_check_that_was_in_line_for_long_and_passes_is_released(self):
        for name, (begins, passed, jobs) in REAL.items():
            with self.subTest(name):
                answer, when = self.wait(begins, self.real(jobs))
                self.assertIsNone(answer)
                self.assertGreater(when - clock(begins), 45 * 60)
                self.assertLessEqual(when - clock(passed), 20)  # and as soon as it has passed

    def test_a_check_that_was_in_line_for_long_and_fails_is_not(self):
        for name, (begins, passed, jobs) in REAL.items():
            for end in "failure", "cancelled", "timed_out":
                with self.subTest(name, end=end), self.assertRaisesRegex(SystemExit, "x86_64-unknown-linux-gnu.* didn't pass"):
                    self.wait(begins, self.real(jobs, {LINUX: end}))
                self.assertGreaterEqual(self.ended, clock(passed))

    def test_a_line_of_hours_at_any_place_is_waited_out(self):
        later = lambda *times: tuple(f"{int(t[:2]) + 4:02}{t[2:]}" for t in times)
        begins, _, jobs = REAL["88273e181 (waited for from run 53260761436)"]
        number, build = ("07:00:05", *later("07:00:05", "07:00:15")), ("07:00:05", *later("07:32:42", "07:39:03"))
        after = lambda first: {name: later(*times) for name, times in jobs.items() if name not in first}
        for first in {r.NUMBER: number}, {r.NUMBER: jobs[r.NUMBER], "build (x86_64-unknown-linux-gnu)": build}:
            with self.subTest(list(first)[-1]):
                answer, when = self.wait(begins, self.real(first | after(first)))
                self.assertIsNone(answer)
                self.assertGreaterEqual(when, clock("12:23:49"))

    def test_one_that_is_gone_or_never_ends_is_given_up(self):
        built = [job(r.NUMBER), job("build (x86_64-unknown-linux-gnu)")]
        stuck = [*built, job(WINDOWS), job(ARM), job(LINUX, "in_progress")]
        # A Mac in line says nothing about the others.
        for name, there in (("never listed", [*built, job(r.MAC, "queued")]), ("never ends", stuck), ("nothing at all", []),
                            ("never ends, and another is in line", [*stuck, job("container (amd64)", "queued")])):
            with self.subTest(name), self.assertRaisesRegex(SystemExit, "Still waiting for .*x86_64-unknown-linux-gnu"):
                self.wait("07:00:00", lambda _: there)
            self.assertAlmostEqual(self.ended - clock("07:00:00"), r.STILL * 60, delta=60)

    def test_an_older_one_ends_quietly_once_a_newer_release_has_it(self):
        begins, _, jobs = REAL["5f687ed64 (waited for from run 53259502761)"]
        newer = lambda now: "v2-2.0.1240" if now >= clock("08:24:30") else None
        for ends in {}, {LINUX: "failure"}:
            answer, when = self.wait(begins, self.real(jobs, ends), newer, commit="5f687ed64")
            self.assertEqual(answer, "v2-2.0.1240")
            self.assertLess(when, clock("08:29:12"))

    def test_it_outlasts_every_job_it_waits_for_and_its_own_job_outlasts_it(self):
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../.github/workflows", r.WORKFLOW)) as file:
            its = {b.split(":")[0]: b for b in re.split(r"\n  (?=[a-z-]+:\n)", file.read())}
        limit = lambda name: int(re.search(r"\n    timeout-minutes: (\d+)", its[name])[1])
        for name in "resolve-version", "build-binaries", "check-binaries", "build-container":
            self.assertLess(limit(name), r.STILL)
        self.assertEqual(limit("release"), 360)  # GitHub's most: a shorter one would end the wait for a machine


if __name__ == "__main__":
    unittest.main()
