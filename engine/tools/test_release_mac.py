#!/usr/bin/env python3
"""What a release Mac takes, against a real git history and a made-up GitHub."""

import os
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

    def take(self, pushes=None, do=None):
        """pushes: commits by index, oldest first. Each push's run is its place."""
        runs = lambda: [{"id": i, "head_sha": self.commits[i], "created_at": f"2026-12-30T10:0{i}:00Z"} for i in pushes or range(1, len(self.commits))]

        def api(path):
            if path.startswith("actions/workflows/"):
                return {"workflow_runs": runs()}
            if path.startswith("actions/artifacts"):
                commit = path.split("mac-takes-")[1].split("&")[0]
                return {"artifacts": [{"workflow_run": {"id": i}} for i in self.takes.get(commit, [])]}
            return {"jobs": self.jobs.get(int(path.split("/")[2]), PASSED)}
        with mock.patch.object(r, "api", api):
            if do:
                return do()
            found = r.take(HERE)
        return found and self.commits.index(found[0])

    def carried(self, place, meanwhile=lambda: None):
        """Whether the push at this place leaves its Linux and Windows programs to a newer one."""
        with mock.patch.dict(os.environ, GITHUB_SHA=self.commits[place]), mock.patch.object(r.time, "sleep", lambda _: meanwhile()):
            return bool(self.take(do=r.carried))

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

    def test_a_landing_while_this_mac_waited_to_hear_is_taken(self):
        self.jobs[3] = [job(r.AHEAD, "in_progress")]

        def meanwhile(_):
            self.commits.append(self.commit())
            # The one it waited for has given way to the newer one, so nobody builds its other programs.
            self.jobs[3] = [job(r.AHEAD), job(r.NUMBER), job("build (${{ matrix.target }})", conclusion="skipped")]
        with mock.patch.object(r.time, "sleep", meanwhile):
            self.assertEqual(self.take(), 4)

    def test_an_older_push_leaves_its_builds_to_a_newer_one_that_can_be_released(self):
        self.assertTrue(self.carried(2))
        self.assertTrue(self.carried(1))

    def test_the_newest_one_never_gives_way_however_fast_changes_land(self):
        self.assertFalse(self.carried(3))
        # Nobody knows yet whether the newer one needs a build, so it can't be counted on.
        for looking in [], [job(r.AHEAD, "in_progress")], [job(r.AHEAD)]:
            self.jobs[3] = looking
            self.assertFalse(self.carried(2))
            self.assertTrue(self.carried(1))

    def test_nothing_gives_way_to_one_that_cant_be_released(self):
        for end in "failure", "cancelled", "skipped":
            with self.subTest(end):
                self.jobs[3] = [job(r.AHEAD), job(r.NUMBER), job("build (x86_64-unknown-linux-gnu)", conclusion=end)]
                self.assertFalse(self.carried(2))

    def test_what_a_mac_has_is_finished(self):
        self.takes[self.commits[2]] = [OTHER]
        for mac in job(r.MAC, "in_progress"), job(r.MAC):
            self.jobs[OTHER] = [mac]
            self.assertFalse(self.carried(2))
        self.takes[self.commits[2]] = [2]  # its own Mac
        self.jobs[2] = [*PASSED, job(r.MAC, "in_progress")]
        self.assertFalse(self.carried(2))
        self.jobs[2] = [*PASSED, job(r.MAC, conclusion="failure")]
        self.assertTrue(self.carried(2))

    def test_what_a_mac_chose_just_before_is_finished_too(self):
        def says_so():
            self.takes[self.commits[2]], self.jobs[OTHER] = [OTHER], [job(r.MAC, "in_progress")]
        self.assertFalse(self.carried(2, says_so))

    def test_the_one_this_mac_waited_for_stays_in_reach_however_many_land_meanwhile(self):
        self.jobs[3], pushes = [job(r.AHEAD, "in_progress")], [1, 2, 3]

        def meanwhile(_):
            self.commits.append(self.commit())
            self.jobs.update({3: PASSED, 4: [job(r.AHEAD, "in_progress")]})
            pushes[:] = [4]  # the others are past what GitHub is asked for
        with mock.patch.object(r.time, "sleep", meanwhile):
            self.assertEqual(self.take(pushes), 3)

    def test_what_is_released_needs_no_builds(self):
        self.git("tag", "v2-2.0.69", self.commits[3])
        self.assertTrue(self.carried(3))
        self.assertTrue(self.carried(2))

    def test_versions_only_go_up_and_dont_depend_on_what_came_out_meanwhile(self):
        first = [r.version(c) for c in self.commits[1:]]
        self.assertEqual(first, ["v2-2.0.67", "v2-2.0.68", "v2-2.0.69"])
        self.git("tag", "v2-2.0.68", self.commits[2])
        r.run("git", "fetch", "-q", "--tags")
        self.assertEqual([r.version(c) for c in self.commits[1:]], first)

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
        with mock.patch.object(r, "jobs", return_value=going), mock.patch.object(r.time, "sleep"), self.assertRaisesRegex(SystemExit, "Still waiting"):
            r.wait(3, 0)


if __name__ == "__main__":
    unittest.main()
