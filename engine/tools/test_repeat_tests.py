import contextlib
import io
import os
import select
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).parent))
import repeat_tests

SOURCE = """\
fn helper() {
    work();
}

/// What it shows.
#[test]
#[cfg(unix)]
fn first() {
    if ready() {
        check();
    }
}

mod inner {
    #[tokio::test(flavor = "multi_thread")]
    async fn second() {
        check();
    }

    #[test]
    fn third() {}
}
"""


class WhichTests(unittest.TestCase):
    def test_reads_the_new_lines_of_each_rust_file(self):
        diff = ("--- a/engine/a.rs\n+++ b/engine/a.rs\n@@ -3 +3,2 @@ fn x() {\n-old\n+new\n+new\n@@ -9,2 +10,0 @@\n-gone\n-gone\n"
                "--- a/engine/b.py\n+++ b/engine/b.py\n@@ -1 +1 @@\n-old\n+new\n")
        self.assertEqual(repeat_tests.changed_lines(diff), {"engine/a.rs": {3, 4, 10}})

    def test_finds_the_tests_that_changed_lines_are_part_of(self):
        line = {text.strip(): number for number, text in enumerate(SOURCE.splitlines(), 1)}
        for changed, tests in [
            ("work();", []),
            ("if ready() {", ["first"]),
            ('#[tokio::test(flavor = "multi_thread")]', ["second"]),
            ("fn third() {}", ["third"]),
            ("mod inner {", []),
        ]:
            with self.subTest(changed):
                self.assertEqual(repeat_tests.tests_at(SOURCE, {line[changed]}), tests)


class Repeating(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)

    def program(self, body):
        """A test program, made of shell. Its `$2` is the test to run."""
        path = self.folder / "program"
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)
        return str(path)

    def repeat(self, body, *names, **how):
        tests = [repeat_tests.Test(self.program(body), self.folder, name) for name in names]
        ran, failed = repeat_tests.repeat(tests, **{"crowd": 4, "runs": 20, "budget": 60, **how})
        said, self.output = io.StringIO(), self.folder / "output"
        with contextlib.redirect_stdout(said), mock.patch.dict(os.environ, {"GITHUB_OUTPUT": str(self.output)}):
            passed = repeat_tests.report(ran, failed)
        return passed, said.getvalue()

    def test_says_which_test_failed_by_chance_and_with_what(self):
        # Only one run can make the file, so one of the 20 fails. mkdir won't do: on Ubuntu 26.04, two at once can both succeed.
        passed, said = self.repeat(
            'case $2 in *steady) exit 0;; esac\n(set -C; : > once) 2>/dev/null || exit 0\n'
            "echo \"thread 'x' panicked at a.rs:1:\"\necho 'no reply yet'\nexit 101\n", "m::steady", "m::shaky")
        self.assertFalse(passed)
        self.assertIn("m::steady: failed 0 of 20\n", said)
        self.assertIn("m::shaky: failed 1 of 20\n    thread 'x' panicked at a.rs:1:\n    no reply yet\n", said)
        self.assertIn("repeat_tests.py shaky\n", said)
        self.assertEqual(self.output.read_text(), "failed=shaky\n")

    def test_runs_every_test_once_when_time_is_up_at_once(self):
        passed, said = self.repeat("exit 0\n", "one", "two", "three", crowd=1, budget=0)
        self.assertTrue(passed)
        self.assertEqual(said, "one: failed 0 of 1\ntwo: failed 0 of 1\nthree: failed 0 of 1\n")

    def test_stops_a_run_that_hangs_and_counts_it(self):
        with mock.patch.object(repeat_tests, "HUNG", 0.2):
            passed, said = self.repeat("sleep 600\n", "stuck", runs=1)
        self.assertFalse(passed)
        self.assertIn("stuck: failed 1 of 1\n    \n    still running after 0.2 s, so it was stopped\n", said)

    def test_ends_what_a_run_started_too(self):
        run = subprocess.Popen(["sh", "-c", "sleep 600 & echo started; wait"], stdout=subprocess.PIPE, start_new_session=True)
        self.addCleanup(run.stdout.close)
        run.stdout.readline()
        repeat_tests.end(run)
        # The sleep has this pipe too, so it closes only when both are gone.
        self.assertTrue(select.select([run.stdout], [], [], 60)[0])

    def test_finds_changed_tests_by_crate_also_in_a_file_git_does_not_have_yet(self):
        git = ["git", "-C", str(self.folder), "-c", "user.name=a", "-c", "user.email=a@b.c"]
        crate = self.folder.resolve() / "engine" / "crates" / "one"
        (crate / "tests").mkdir(parents=True)
        (crate / "Cargo.toml").write_text('[package]\nname = "one"\n')
        (crate / "tests" / "old.rs").write_text(SOURCE)
        for command in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "base"]):
            subprocess.run([*git, *command], check=True)
        (crate / "tests" / "old.rs").write_text(SOURCE.replace("ready()", "set()"))
        (crate / "tests" / "new.rs").write_text("#[test]\nfn fresh() {}\n")
        with mock.patch.object(repeat_tests, "ENGINE", self.folder.resolve() / "engine"):
            self.assertEqual(repeat_tests.changed_tests("HEAD"), {crate: {"first", "fresh"}})

    def test_picks_the_wanted_tests_of_a_crate_and_leaves_ignored_ones(self):
        program = self.program('case "$*" in *--ignored) echo "m::manual: test";; '
                               '*) printf "%s: test\\n" m::wanted m::manual other;; esac\n')
        other = Path("another-crate")
        found = repeat_tests.find([(program, self.folder), ("unused", other)], {self.folder: {"wanted", "manual"}})
        self.assertEqual(found, [repeat_tests.Test(program, self.folder, "m::wanted")])


if __name__ == "__main__":
    unittest.main()
