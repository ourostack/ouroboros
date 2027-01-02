#!/usr/bin/env python3
"""What a release Mac takes, against a real git history and a made-up GitHub."""

import contextlib
import io
import os
import re
import subprocess
import tempfile
import textwrap
import unittest
from unittest import mock

import release_ahead
import release_mac as r

HERE, OTHER, QUEUE = 900, 901, 902


def job(name, status="completed", conclusion="success"):
    return {"name": name, "status": status, "conclusion": conclusion if status == "completed" else None}


PASSED = [job(r.AHEAD), job("resolve release version"), job("build (x86_64-unknown-linux-gnu)"), job("container (amd64)")]
# What GitHub lists for jobs that never started (run 53314665558). Their names keep what would have filled them in.
SKIPPED = [job(name, conclusion="skipped") for name in ("build (${{ matrix.target }}${{ (matrix.half && format(', {0}', matrix.half)) }})",
                                                        "container (${{ matrix.arch }})", "check (${{ matrix.target }})")]
LEFT_TO_THE_QUEUE = [job(r.AHEAD), job(r.NUMBER), *SKIPPED]


class GitHub:
    """The merge queue's runs of some commits, each {id, head_sha, conclusion, jobs, artifacts}."""

    def __init__(self, *runs):
        self.runs = runs

    def __call__(self, path):
        if path.startswith("actions/workflows/"):
            workflow, commit, event = re.match(r"actions/workflows/(.+)/runs\?head_sha=(\w+)&event=(\w+)", path).groups()
            assert (workflow, event) == (r.WORKFLOW, "merge_group")
            return {"workflow_runs": [{"id": run["id"], "head_sha": commit, "event": event, "conclusion": run["conclusion"],
                                       "status": "completed" if run["conclusion"] else "in_progress"} for run in self.runs if run["head_sha"] == commit]}
        its = next(run for run in self.runs if run["id"] == int(path.split("/")[2]))
        return {"artifacts": [{"name": name, "expired": name in its.get("expired", ())} for name in its["artifacts"]]} if "/artifacts" in path else {"jobs": its["jobs"]}


def queue_run(commit, conclusion="success", jobs=None, **more):
    jobs = [*PASSED[1:], *map(job, r.CHECKS)] if jobs is None else jobs
    return {"id": QUEUE, "head_sha": commit, "conclusion": conclusion, "jobs": jobs, "artifacts": [f"ahead-{t}-{commit}" for t in release_ahead.OTHER_TARGETS], **more}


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
        self.queue = GitHub()
        self.started, self.empty = [], 0  # the runs started on main by hand or by `again`, and how often GitHub lists none of them
        self.ends = {}  # a push's run: its conclusion
        slept = mock.patch.object(r.time, "sleep")
        slept.start()
        self.addCleanup(slept.stop)

    def commit(self):
        self.git("commit", "-q", "--allow-empty", "-m", "a change")
        return self.git("rev-parse", "HEAD")

    def github(self):
        """Each push's run is its commit's place."""
        runs = [{"id": i, "event": "push", "head_sha": c, "created_at": f"2026-12-30T10:0{i}:00Z", "conclusion": self.ends.get(i)} for i, c in enumerate(self.commits) if i]

        def api(path):
            if "event=workflow_dispatch" in path:
                self.empty -= 1
                return {"workflow_runs": [] if self.empty >= 0 else list(self.started)}
            if "event=merge_group" in path or f"runs/{QUEUE}" in path or f"runs/{QUEUE + 1}" in path:
                return self.queue(path)
            if path.startswith("actions/workflows/"):
                return {"workflow_runs": runs}
            if path.startswith("actions/artifacts"):
                commit = path.split("mac-takes-")[1].split("&")[0]
                return {"artifacts": [{"workflow_run": {"id": i}} for i in self.takes.get(commit, [])]}
            return {"jobs": self.jobs.get(int(path.split("/")[2]), PASSED)}
        return mock.patch.object(r, "api", api)

    def take(self):
        """The place of the commit it builds, or that and "again"."""
        with self.github():
            found = r.take(HERE)
        place = found and self.commits.index(found[0])
        return (place, "again") if found and not found[1] else place

    def start(self, commit, conclusion=None):
        self.started.append({"id": 50 + len(self.started), "event": "workflow_dispatch", "head_sha": commit, "created_at": "2026-12-30T11:00:00Z", "conclusion": conclusion})

    def again(self, place, lost_answers=0):
        """How many runs it started."""
        before, real, lost = len(self.started), r.run, [lost_answers]

        def run(*command):
            if command[0] != "gh":
                return real(*command)
            self.assertEqual(command, ("gh", "workflow", "run", r.WORKFLOW, "--repo", "o/r", "--ref", "main"))
            self.start(self.git("rev-parse", "main"))
            lost[0] -= 1
            if lost[0] >= 0:
                raise subprocess.CalledProcessError(1, command)
        with self.github(), mock.patch.object(r, "run", run), mock.patch.dict(os.environ, GITHUB_REPOSITORY="o/r"):
            r.again(self.commits[place])
        return len(self.started) - before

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

    def test_one_whose_other_builds_were_left_to_the_queue_can_be_taken(self):
        self.jobs[3] = LEFT_TO_THE_QUEUE
        for its in queue_run(self.commits[3]), queue_run(self.commits[3], None, [*PASSED[1:], job(r.CHECKS[0], "queued")]):
            with self.subTest(its["conclusion"]):
                self.queue = GitHub(its)
                self.assertEqual(self.take(), 3)

    def test_one_that_the_queue_then_didnt_pass_lets_the_one_before_it_out(self):
        self.jobs[3] = self.jobs[2] = LEFT_TO_THE_QUEUE
        self.queue = GitHub(queue_run(self.commits[3], "failure"), queue_run(self.commits[2], id=QUEUE + 1))
        self.assertEqual(self.take(), 2)

    def test_one_whose_programs_the_queue_lost_is_built_anew_and_only_once(self):
        """Run 53266771970 was cancelled more than an hour after its commit had landed (2 January 2027, ourostack/.github#922)."""
        self.jobs[3] = LEFT_TO_THE_QUEUE
        for why, runs in {"cancelled": [queue_run(self.commits[3], "cancelled")], "never listed": [], "its programs are gone": [queue_run(self.commits[3], artifacts=[])]}.items():
            with self.subTest(why):
                self.queue, self.started = GitHub(*runs), []
                self.assertEqual(self.take(), (3, "again"))
                self.assertEqual([self.again(3), self.again(3)], [1, 0])
                self.assertIsNone(self.take())  # that run has the older ones too
                self.started[0]["conclusion"] = "failure"
                self.assertEqual(self.again(3), 0)
                self.assertEqual(self.take(), 2)

    def test_it_isnt_built_anew_when_something_has_it(self):
        self.start(self.commits[2])  # before it landed
        self.assertEqual(self.again(3), 1)
        self.started.clear()
        self.commits.append(self.commit())
        for ends, starts in (None, 0), ("failure", 0), ("cancelled", 1):
            with self.subTest(ends):
                self.ends[4] = ends
                self.assertEqual(self.again(3), starts)  # a newer push releases it, unless somebody stopped that
        self.started.clear()
        self.git("tag", "v2-2.0.70", self.commits[4])
        self.assertEqual(self.again(3), 0)

    def test_a_newer_one_that_failed_isnt_built_again_for_the_sake_of_one_the_queue_lost(self):
        self.commits.append(self.commit())
        self.jobs[4] = [job(r.AHEAD), job(r.NUMBER), job("build (x86_64-unknown-linux-gnu)", conclusion="failure")]
        self.jobs[3] = LEFT_TO_THE_QUEUE
        self.queue = GitHub(queue_run(self.commits[3], "cancelled"))
        self.assertEqual(self.take(), 2)

    def test_a_windows_only_manual_run_doesnt_take_a_lost_release(self):
        self.jobs[3] = LEFT_TO_THE_QUEUE
        self.queue = GitHub(queue_run(self.commits[3], "cancelled"))
        self.start(self.commits[3], "success")
        self.jobs[self.started[0]["id"]] = [job(r.MAC, conclusion="skipped"), job(r.RELEASE, conclusion="skipped")]
        self.assertEqual(self.take(), (3, "again"))
        self.assertEqual(self.again(3), 1)
        self.assertEqual(self.again(3), 0)

    def test_recovery_retries_a_lost_fetch_or_unreadable_answer_before_starting(self):
        real = r.fetch_main
        for error in [subprocess.CalledProcessError(1, ["git", "fetch"]), ValueError("not json")]:
            self.started.clear()
            def fetching():
                if fetching.first:
                    fetching.first = False
                    raise error
                return real()
            fetching.first = True
            with mock.patch.object(r, "fetch_main", fetching):
                self.assertEqual(self.again(3), 1)

    def test_a_lost_or_an_empty_answer_doesnt_start_a_second_one(self):
        self.assertEqual(self.again(3, lost_answers=1), 1)
        self.empty = 2
        self.assertEqual(self.again(3), 0)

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
            self.assertEqual(r.wait(3, 0, self.commits[2]), ("v2-2.0.69", None))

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
        """(the release that has it, when). It never looked at the queue's run."""
        now = [clock(begins)]
        with mock.patch.object(r.time, "monotonic", lambda: now[0]), mock.patch.object(r.time, "sleep", lambda s: now.__setitem__(0, now[0] + s)), \
                mock.patch.object(r, "jobs", lambda _: jobs_at(now[0])), mock.patch.object(r, "released", lambda _: out(now[0])), \
                mock.patch.object(r.subprocess, "run"):
            try:
                tag, queue = r.wait(3, r.STILL, commit)
                self.assertIsNone(queue)
                return tag, now[0]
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


# The five releases that were open at once on 2 January 2027, 16:38 UTC (ourostack/.github#922). For each: when its push decided what to
# build, and when the last jobs of the queue's own run of that commit got in line, began and ended ("": not yet when this was read, at
# 16:46:51). Every one of them started four builds, three checks and two containers of its own. All the builds of each queue run had passed.
OPEN_AT_ONCE = {
    "05d55aa63": ("16:13:48", {WINDOWS: ("15:53:29", "16:17:14", "16:18:06"), ARM: ("15:53:29", "16:06:48", "16:07:14"), LINUX: ("15:53:29", "16:19:12", "16:25:11")}),
    "713863abc": ("16:30:01", {WINDOWS: ("15:54:49", "16:23:03", "16:24:04"), ARM: ("15:54:49", "16:06:18", "16:06:52"), LINUX: ("15:54:49", "16:22:11", "16:28:02")}),
    "709a752bf": ("16:43:15", {WINDOWS: ("16:37:11", "", ""), ARM: ("16:37:11", "16:44:55", "16:45:22"), LINUX: ("16:37:11", "16:42:38", "")}),
    "9efb52fb0": ("16:43:28", {WINDOWS: ("16:37:00", "", ""), ARM: ("16:37:00", "16:42:47", "16:43:12"), LINUX: ("16:37:00", "16:43:39", "")}),
    "9fb1c98be": ("16:45:03", {WINDOWS: ("16:38:34", "", ""), ARM: ("16:38:34", "16:45:54", "16:46:08"), LINUX: ("16:38:34", "16:46:04", "")}),
}
BUILDS = [job(r.NUMBER), *(job(f"build ({t})") for t in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-pc-windows-msvc, ouro-v2", "x86_64-pc-windows-msvc, senses")),
          job("container (amd64)"), job("container (arm64)")]


def at_that_time(commit, checks, now):
    later = lambda text: clock(text) if text else 10**9
    jobs = [job(name, "queued" if now < later(began) else "in_progress" if now < later(ended) else "completed") for name, (_, began, ended) in checks.items()]
    passed = all(j["conclusion"] for j in jobs)
    return queue_run(commit, "success" if passed else None, [*BUILDS, *jobs], **({} if passed else {"artifacts": []}))


class LeftToTheQueue(unittest.TestCase):
    def ask(self, *runs, commit="abc"):
        with mock.patch.object(r, "api", GitHub(*runs)):
            return r.the_queues(commit)

    def test_none_of_the_five_open_at_once_builds_again_what_the_queue_has(self):
        for commit, (decided, checks) in OPEN_AT_ONCE.items():
            with self.subTest(commit):
                self.assertEqual(self.ask(at_that_time(commit, checks, clock(decided)), commit=commit), (QUEUE, None))

    def test_it_builds_when_the_queue_has_nothing_to_give(self):
        going = [*BUILDS, job(LINUX, "queued")]
        for name, (why, *runs) in {
            "no run": [r.GONE],
            "another commit's": [r.GONE, queue_run("def")],
            "failed": [r.FAILED, queue_run("abc", "failure")],
            "cancelled": [r.CANCELLED, queue_run("abc", "cancelled")],
            "cancelled after a check had failed": [r.FAILED, queue_run("abc", "cancelled", [*going, job(WINDOWS, conclusion="failure")])],
            "cancelled, and GitHub doesn't say how its jobs ended": [r.GONE, queue_run("abc", "cancelled", [])],
            "one cancelled and one failed": [r.FAILED, queue_run("abc", "failure"), queue_run("abc", "cancelled") | {"id": OTHER}],
            "still going, and a check failed": [r.FAILED, queue_run("abc", None, [*going, job(WINDOWS, conclusion="failure")])],
            "still going, and a container failed": [r.FAILED, queue_run("abc", None, [*going, job("container (arm64)", conclusion="failure")])],
            "being cancelled": [r.CANCELLED, queue_run("abc", None, [*going, job(WINDOWS, conclusion="cancelled")])],
            "hasn't decided whether it builds": [r.GONE, queue_run("abc", None, [job(r.NUMBER, "queued")])],
            "had nothing to build": [r.GONE, queue_run("abc", "success", [job(r.NUMBER), *SKIPPED], artifacts=[])],
            "its programs are gone": [r.GONE, queue_run("abc", expired=[f"ahead-{WINDOWS[7:-1]}-abc"])],
            "one was never handed over": [r.GONE, queue_run("abc", artifacts=[f"ahead-{LINUX[7:-1]}-abc", f"ahead-{ARM[7:-1]}-abc"])],
        }.items():
            with self.subTest(name):
                self.assertEqual(self.ask(*runs), (None, why))

    def test_one_that_passed_counts_beside_one_that_didnt(self):
        for other in "cancelled", "failure":
            self.assertEqual(self.ask(queue_run("abc", other) | {"id": OTHER}, queue_run("abc")), (QUEUE, None))

    def wait(self, begins, runs_at, push=LEFT_TO_THE_QUEUE, out=lambda now: None):
        now = [clock(begins)]
        api = lambda path: GitHub(*runs_at(now[0]))(path) if "merge_group" in path or f"runs/{QUEUE}/" in path else {"jobs": push}
        with mock.patch.object(r.time, "monotonic", lambda: now[0]), mock.patch.object(r.time, "sleep", lambda s: now.__setitem__(0, now[0] + s)), \
                mock.patch.object(r, "api", api), mock.patch.object(r, "released", lambda _: out(now[0])), mock.patch.object(r.subprocess, "run"):
            try:
                return r.wait(3, r.STILL, "abc")
            finally:
                self.ended = now[0]

    def test_the_release_waits_for_the_queues_run_and_says_which(self):
        for commit in "05d55aa63", "713863abc":
            decided, checks = OPEN_AT_ONCE[commit]
            with self.subTest(commit):
                self.assertEqual(self.wait(decided, lambda now: [at_that_time("abc", checks, now)]), (None, QUEUE))
                self.assertLessEqual(self.ended - max(clock(decided), clock(checks[LINUX][2])), 60)

    def test_a_queue_run_that_fails_late_ends_the_release_at_once(self):
        decided, checks = OPEN_AT_ONCE["05d55aa63"]
        for end, stops, says in (("failure", SystemExit, f"x86_64-unknown-linux-gnu.* didn't pass in run {QUEUE}"),
                                 ("timed_out", SystemExit, "didn't pass"), ("cancelled", r.Lost, "cancelled")):
            def runs(now):
                its = at_that_time("abc", checks, now)
                return [its if its["conclusion"] is None else its | {"conclusion": end, "jobs": [*its["jobs"][:-1], job(LINUX, conclusion=end)]}]
            with self.subTest(end), self.assertRaisesRegex(stops, says):
                self.wait(decided, runs)
            self.assertLessEqual(self.ended - clock(checks[LINUX][2]), 60)

    def test_a_failed_check_beside_a_cancelled_one_isnt_lost(self):
        ends = [job(WINDOWS, conclusion="failure"), job(ARM), job(LINUX, conclusion="cancelled")]
        seen = []

        def runs(_):
            seen.append(1)
            return [queue_run("abc", None, [*BUILDS, job(LINUX, "queued")] if len(seen) < 4 else [*BUILDS, *ends])]
        with self.assertRaisesRegex(SystemExit, "windows.* didn't pass"):
            self.wait("16:30:01", runs)

    def test_one_that_had_ended_badly_before_the_release_looked_ends_it_too(self):
        nothing_built = queue_run("abc", "success", [job(r.NUMBER), *SKIPPED], artifacts=[])
        for runs, stops, after in (([queue_run("abc", "failure")], SystemExit, 0), ([queue_run("abc", "cancelled")], r.Lost, 0),
                                   ([], r.Lost, sum(r.ASK_AGAIN)), ([nothing_built], r.Lost, sum(r.ASK_AGAIN))):
            with self.subTest(runs), self.assertRaises(stops):
                self.wait("16:30:01", lambda _: runs)
            self.assertEqual(self.ended, clock("16:30:01") + after)

    def test_an_empty_answer_isnt_the_end_of_a_finished_mac_build(self):
        good = queue_run("abc")
        going = queue_run("abc", None, [*BUILDS, job(LINUX, "queued")])
        for what, empty in {"no run": [], "no job": [going | {"jobs": []}], "no programs": [good | {"artifacts": []}]}.items():
            for seconds in 1, 60:
                with self.subTest(what, seconds=seconds):
                    until = clock("16:30:01") + seconds
                    self.assertEqual(self.wait("16:30:01", lambda now: empty if now < until else [good]), (None, QUEUE))
                    self.assertLess(self.ended - until, 60)

    def test_one_that_gets_stuck_in_the_queue_is_lost(self):
        for its in queue_run("abc", None, [*BUILDS, job(LINUX, "in_progress")]), None:
            first = queue_run("abc", None, [*BUILDS, job(LINUX, "queued")])
            with self.subTest(its), self.assertRaisesRegex(r.Lost, f"{QUEUE} hasn't moved"):
                self.wait("16:30:01", lambda now: [first if now == clock("16:30:01") else its or first | {"jobs": []}])

    def test_what_is_lost_is_said_in_a_way_the_workflow_reads(self):
        for what, fails in ("wait", False), ("fetch", True):
            out = io.StringIO()
            with mock.patch.object(r, what, side_effect=r.Lost("gone")), mock.patch("sys.argv", ["", what, "--run", "3", "--commit", "abc"]), \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(r.main(), fails)
            self.assertEqual(out.getvalue(), "again=abc\n")

    def test_programs_that_cant_be_fetched_are_lost(self):
        with mock.patch.object(release_ahead, "fetch", side_effect=subprocess.CalledProcessError(1, "gh")) as asked, mock.patch.object(r.time, "sleep"), self.assertRaises(r.Lost):
            r.fetch(QUEUE, "abc", "there")
        self.assertEqual(asked.call_count, 4)

    def test_it_ends_quietly_when_a_newer_release_has_it(self):
        decided, checks = OPEN_AT_ONCE["709a752bf"]
        newer = lambda now: "v2-2.0.1500" if now > clock("17:00:00") else None
        self.assertEqual(self.wait(decided, lambda now: [at_that_time("abc", checks, now)], out=newer), ("v2-2.0.1500", None))

    def test_the_pushs_own_builds_are_used_when_it_has_them(self):
        self.assertEqual(self.wait("16:30:01", lambda _: self.fail("it asked about the queue"), [*PASSED, *map(job, r.CHECKS)]), (None, None))

    def test_what_it_fetches_says_its_on_main_and_a_lost_answer_isnt_the_end(self):
        names, main, commit = ["ouro-v2", "ouro-sense"], "b" * 40, "a" * 40
        record = lambda name, *fields: b"\x1eouro-v2-build:" + (b"" if name == "ouro-v2" else name.encode() + b":") + "|".join(fields).encode() + b"\x1e"
        files, asked = "0" * 40 + "," + "1" * 40, []

        def gh(*command):
            if command[0] == "git":
                return main
            asked.append(command)
            artifact, folder = command[command.index("--name") + 1], command[-1]
            if len(asked) == 1:
                os.makedirs(os.path.join(folder, "half"))
                raise subprocess.CalledProcessError(1, command)
            os.makedirs(folder)
            for name in names:
                with open(os.path.join(folder, name + (".exe" if "windows" in artifact else "")), "wb") as file:
                    file.write(b"code" + record(name, commit, "", "", "false", "v2-2.0.99", "", files, "," * 84) + b"more")

        with tempfile.TemporaryDirectory() as there, mock.patch.object(r, "run", gh), mock.patch.object(release_ahead.numbers, "run", gh), \
                mock.patch.object(r, "version", return_value="v2-2.0.99"), mock.patch.object(release_ahead, "on_main", return_value=True), \
                mock.patch.object(release_ahead, "MAC_TARGETS", release_ahead.MAC_TARGETS), mock.patch.object(r.time, "sleep"), \
                mock.patch.dict(os.environ, GITHUB_REPOSITORY="o/r"), mock.patch("builtins.open", self.inventory(names)):
            r.fetch(QUEUE, commit, there)
            self.assertEqual({a[a.index("--name") + 1] for a in asked}, {f"ahead-{t}-{commit}" for t in release_ahead.OTHER_TARGETS})
            self.assertTrue(all(str(QUEUE) in a for a in asked))
            self.assertEqual(sorted(os.listdir(there)), sorted(release_ahead.OTHER_TARGETS))
            for target in release_ahead.OTHER_TARGETS:
                for name in names:
                    with open(os.path.join(there, target, name + (".exe" if "windows" in target else "")), "rb") as file:
                        self.assertEqual(file.read(), b"code" + record(name, commit, main, "true", "false", "v2-2.0.99", commit, files, "") + b"more")

    @staticmethod
    def inventory(names):
        real = open
        return lambda path, *more, **rest: io.StringIO("\n".join(names)) if str(path).endswith("release-binaries.txt") else real(path, *more, **rest)


class Workflow(unittest.TestCase):
    """The lines of the workflow that decide and use what release_mac.py answers."""

    @classmethod
    def setUpClass(cls):
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../.github/workflows", r.WORKFLOW)) as file:
            cls.jobs = {b.split(":")[0]: b for b in re.split(r"\n  (?=[a-z-]+:\n)", file.read())}

    def step(self, job_, name):
        step = next(s for s in self.jobs[job_].split("\n      - ") if f"name: {name}\n" in s)
        return textwrap.dedent(re.search(r"\n        run: (?:&\S+ )?\|\n((?:          .*\n|\n)*)", step + "\n")[1])

    def number(self, answer, **env):
        """What `resolve-version` answers, with a git and a python3 of our own."""
        script = re.sub(r"\$\{\{.*?\}\}", "false", self.step("resolve-version", "Number this commit"))
        with tempfile.TemporaryDirectory() as there:
            for name, lines in {"python3": f'case "$*" in *" version") echo version=v2-2.0.99; echo released= ;; *" queue "*) {answer} ;; *changed*) echo changed=true ;; esac',
                                "timeout": 'shift; exec "$@"'}.items():
                with open(os.path.join(there, name), "w") as file:
                    file.write(f"#!/bin/bash\n{lines}\n")
                os.chmod(os.path.join(there, name), 0o755)
            out = os.path.join(there, "out")
            env = {"PATH": f"{there}:{os.environ['PATH']}", "RUNNER_TEMP": there, "GITHUB_OUTPUT": out, "GITHUB_SHA": "a" * 40, "GITHUB_REF": "refs/heads/main", "BASE": "", **env}
            subprocess.run(["bash", "-eo", "pipefail", "-c", script], env=env, check=True, capture_output=True)
            with open(out) as file:
                return dict(line.split("=", 1) for line in file.read().split())

    def test_a_push_builds_only_what_the_queue_doesnt_have(self):
        self.assertEqual(self.number("echo queue=902", GITHUB_EVENT_NAME="push"), {"version": "v2-2.0.99", "publish": "true", "build": "false"})
        # Also when GitHub doesn't answer: building it once too often is better than not at all.
        for answer in "echo queue=", "exit 1":
            self.assertEqual(self.number(answer, GITHUB_EVENT_NAME="push")["build"], "true")

    def test_mains_caches_are_made_again_when_a_system_has_none(self):
        """A push that leaves its builds to the queue saves no cache, so a Linux one that GitHub threw away would stay away."""
        script = self.step("ahead", "Say whether the libraries changed")
        for gone, changed in ((), ""), (("x86_64-unknown-linux-gnu",), "libraries=changed\n"), (("x86_64-pc-windows-msvc",), "libraries=changed\n"):
            with self.subTest(gone), tempfile.TemporaryDirectory() as there:
                for name, lines in {"git": "exit 0", "gh": f'case "$2" in {"|".join(f"*release-{t}-" for t in gone) or "none"}) echo 0 ;; *) echo 1 ;; esac'}.items():
                    with open(os.path.join(there, name), "w") as file:
                        file.write(f"#!/bin/bash\n{lines}\n")
                    os.chmod(os.path.join(there, name), 0o755)
                out = os.path.join(there, "out")
                open(out, "w").close()
                subprocess.run(["bash", "-eo", "pipefail", "-c", script], check=True, env={"PATH": f"{there}:{os.environ['PATH']}", "GITHUB_OUTPUT": out, "GITHUB_REPOSITORY": "o/r", "BEFORE": "a"})
                with open(out) as file:
                    self.assertEqual(file.read(), changed)

    def test_the_release_takes_them_from_one_place_or_the_other(self):
        release = self.jobs["release"]
        when = {name: re.search(rf"name: {name}\n +if: (.+)", release)[1] for name in
                ("Take its Linux and Windows programs from the queue's run", "Check that they say what they are", "Package them", "Download its Linux and Windows archives")}
        self.assertEqual(list(when.values()), ["env.COMMIT && env.QUEUE"] * 3 + ["env.COMMIT && !env.QUEUE"])
        self.assertLess(release.index("name: Package them"), release.index("name: Check that all five are here"))

    def test_what_the_queue_lost_goes_to_a_job_that_only_starts_a_run(self):
        for said, out, env in (("again=abc", "again=abc\n", ""), ("released=\nqueue=902", "", "COMMIT=abc\nPUBLISH=true\nQUEUE=902\n"), ("released=v2-2.0.99\nqueue=", "", "")):
            with self.subTest(said), tempfile.TemporaryDirectory() as there:
                with open(os.path.join(there, "python3"), "w") as file:
                    file.write(f"#!/bin/bash\necho '{said}'\n")
                os.chmod(os.path.join(there, "python3"), 0o755)
                files = {name: os.path.join(there, name) for name in ("GITHUB_OUTPUT", "GITHUB_ENV")}
                for file in files.values():
                    open(file, "w").close()
                subprocess.run(["bash", "-eo", "pipefail", "-c", self.step("release", "Wait for its Linux and Windows builds")], check=True, capture_output=True,
                               env={"PATH": f"{there}:{os.environ['PATH']}", "RUNNER_TEMP": there, "ITS_COMMIT": "abc", "ITS_RUN": "3", "TO_PUBLISH": "true", **files})
                for name, has in ("GITHUB_OUTPUT", out), ("GITHUB_ENV", env):
                    with open(files[name]) as file:
                        self.assertEqual(file.read(), has)
        self.assertEqual({name for name, its in self.jobs.items() if "actions: write" in its}, {"ask", "again"})
        self.assertIn("if: ${{ !cancelled() && (needs.build-macos.outputs.again || needs.release.outputs.again) }}", self.jobs["again"])

    def test_nothing_else_asks_about_the_queue(self):
        for env, build, publish in (({"GITHUB_EVENT_NAME": "workflow_dispatch"}, "true", "true"), ({"GITHUB_EVENT_NAME": "merge_group", "GITHUB_REF": "refs/heads/gh-readonly-queue/main/x"}, "true", "false"),
                                    ({"GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_REF": "refs/heads/branch"}, "true", "false")):
            with self.subTest(env):
                its = self.number("echo asked >&2; exit 9", **env)
                self.assertEqual((its["build"], its["publish"]), (build, publish))


if __name__ == "__main__":
    unittest.main()
