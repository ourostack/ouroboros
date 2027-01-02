#!/usr/bin/env python3
"""Runs the Rust tests a change adds or edits many times, side by side, and says which fail by chance.

    python3 engine/tools/repeat_tests.py                 the tests this branch changes, against origin/main
    python3 engine/tools/repeat_tests.py NAME...         these tests, by their function's name
    python3 engine/tools/repeat_tests.py --base COMMIT   the tests changed since COMMIT

A test that waits for a sign and then checks something that comes true just after it passes until the machine is busy.
More patience doesn't help such a test, and running it again hides it (#5727).

Passing here doesn't prove a test sound. Of five old tests known to fail by chance, this caught three.

Exit codes: 0 all passed or nothing to run, 1 a test failed, 2 it couldn't build or find one.
"""
import argparse
import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections import namedtuple
from pathlib import Path

ENGINE = Path(__file__).resolve().parents[1]

# How many run at once. 24: Claude 2027-01-02, #5727. On a busy Mac with 12 processors, 6 runs in 300 of #6669's old test
# failed at this, and 30 one after another all passed; measured. CI asks for more.
CROWD = 24

# A fault that shows once in 50 runs shows in 300 with a chance of 99.8%. Claude 2027-01-02, #5727; worked out from those.
RUNS = 300

# How long to go on starting runs, for all tests together. Seconds.
# 240: Claude 2027-01-02, #5727. It gives #6652's test, the slowest measured at 18 s, its 300 runs; judgment.
BUDGET = 240

# A run that takes this long hangs. Seconds. 300: Claude 2027-01-02, #5727. Five of the tests' own 60 s waits; judgment.
HUNG = 300

Test = namedtuple("Test", "program folder name")

TEST_MARK = re.compile(r"^(\s*)#\[(?:\w+::)*test(?:\(.*\))?\]\s*$")
FUNCTION = re.compile(r"^\s*(?:pub(?:\([^)]*\))? )?(?:async )?fn (\w+)")


def changed_lines(diff):
    """Each Rust file in a `git diff -U0`, with the numbers of its new or edited lines."""
    files, lines = {}, None
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[4:].removeprefix("b/")
            lines = files.setdefault(path, set()) if path.endswith(".rs") else None
        elif lines is not None and (hunk := re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", line)):
            first, count = int(hunk[1]), int(hunk[2] or 1)
            # Lines only taken out leave a count of 0, and name the line before them.
            lines.update(range(first, first + max(count, 1)))
    return files


def tests_at(source, lines):
    """The tests in `source` that any of `lines` is part of. rustfmt puts a test's last brace under its `#[test]`."""
    found, rows = [], source.splitlines()
    for at, row in enumerate(rows):
        mark = TEST_MARK.match(row)
        if not mark:
            continue
        end = next((i for i in range(at, len(rows)) if rows[i] == mark[1] + "}"), len(rows) - 1)
        name = next((named[1] for r in rows[at:end + 1] if (named := FUNCTION.match(r))), None)
        if name and any(line in lines for line in range(at + 1, end + 2)):
            found.append(name)
    return found


def package_of(path):
    """The folder of the crate that `path` is part of."""
    return next((folder for folder in path.parents if (folder / "Cargo.toml").is_file()), None)


def package_name(folder):
    return re.search(r'^name = "(.+)"', (folder / "Cargo.toml").read_text(), re.M)[1]


def git(*args):
    return subprocess.check_output(["git", "-C", str(ENGINE), "-c", "core.quotePath=false", *args], text=True, errors="replace")


def changed_tests(base):
    """The changed tests' names, by the folder of their crate."""
    top = Path(git("rev-parse", "--show-toplevel").strip()).resolve()
    diff = git("diff", "--no-ext-diff", "--no-color", "-U0", "--diff-filter=d", base, "--", str(ENGINE))
    changed = [(top / path, lines) for path, lines in changed_lines(diff).items()]
    # A file git doesn't have yet is new as a whole.
    changed += [(ENGINE / path, range(1, sys.maxsize)) for path in git("ls-files", "-o", "--exclude-standard", "*.rs").splitlines()]
    tests = {}
    for path, lines in changed:
        names = tests_at(path.read_text(errors="replace"), lines)
        folder = package_of(path)
        if names and folder:
            tests.setdefault(folder, set()).update(names)
    return tests


def packages_with(names):
    """The crates that have a function with one of `names`."""
    function = re.compile(r"\bfn (?:" + "|".join(map(re.escape, names)) + r")\b")
    paths = [ENGINE / path for path in git("ls-files", "-co", "--exclude-standard", "*.rs").splitlines()]
    return {package_of(path) for path in paths if path.is_file() and function.search(path.read_text(errors="replace"))} - {None}


def build(packages):
    """Compiles the tests of `packages` and gives each test program with its crate's folder."""
    which = [arg for folder in packages for arg in ("-p", package_name(folder))]
    # rustup is cargo when called so. The `cargo` found first may be our launcher, which sends the build to another machine.
    built = subprocess.run(["cargo", "test", *which, "--locked", "--no-run", "--message-format=json-render-diagnostics"],
                           executable=shutil.which("rustup"), cwd=ENGINE, stdout=subprocess.PIPE, text=True)
    if built.returncode:
        sys.exit(2)
    made = [json.loads(line) for line in built.stdout.splitlines() if line.startswith("{")]
    return [(one["executable"], Path(one["manifest_path"]).resolve().parent) for one in made
            if one.get("reason") == "compiler-artifact" and one["profile"]["test"] and one["executable"]]


def listed(program, folder, *more):
    said = subprocess.run([program, "--list", "--format=terse", *more], cwd=folder, capture_output=True, text=True, check=True).stdout
    return [line.removesuffix(": test") for line in said.splitlines() if line.endswith(": test")]


def find(programs, wanted):
    """The tests in `programs` with a `wanted` name, apart from ignored ones. `wanted` has the names by crate folder."""
    found = []
    for program, folder in programs:
        names = wanted.get(folder)
        if names:
            ignored = listed(program, folder, "--ignored")
            found += [Test(program, folder, name) for name in listed(program, folder)
                      if name.rsplit("::", 1)[-1] in names and name not in ignored]
    return found


def end(run):
    """Ends a run and whatever it started and left behind."""
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(run.pid, signal.SIGKILL)
    run.wait()


def repeat(tests, crowd=CROWD, runs=RUNS, budget=BUDGET):
    """Runs each test up to `runs` times, in turn, `crowd` at once. Gives how often each ran and what its failures printed."""
    ran, failed = {test: 0 for test in tests}, {test: [] for test in tests}
    turns = (test for _ in range(runs) for test in tests)
    gate, stop, going, stopped = threading.Lock(), time.monotonic() + budget, set(), threading.Event()

    def run_once(test):
        """What a failed run printed, or None when it passed."""
        with tempfile.TemporaryFile() as said:
            # A group of its own, so that ending it reaches the processes the test starts.
            run = subprocess.Popen([test.program, "--exact", test.name], cwd=test.folder, stdin=subprocess.DEVNULL, stdout=said,
                                   stderr=subprocess.STDOUT, start_new_session=True)
            with gate:
                going.add(run)
            late = ""
            try:
                if not stopped.is_set() and run.wait(HUNG) == 0:
                    return None
            except subprocess.TimeoutExpired:
                late = f"\nstill running after {HUNG} s, so it was stopped"
            finally:
                end(run)
                with gate:
                    going.discard(run)
            said.seek(0)
            return said.read().decode(errors="replace") + late

    def work():
        while not stopped.is_set():
            with gate:
                # Every test runs once, however many there are.
                late = time.monotonic() > stop and all(ran.values())
                test = None if late else next(turns, None)
                if test is None:
                    return
                ran[test] += 1
            said = run_once(test)
            if said is not None:
                with gate:
                    failed[test].append(said)

    workers = [threading.Thread(target=work) for _ in range(crowd)]
    for worker in workers:
        worker.start()
    try:
        for worker in workers:
            worker.join()
    finally:
        # After Ctrl-C, which doesn't reach the runs by itself.
        stopped.set()
        with gate:
            left = list(going)
        for run in left:
            end(run)
    return ran, failed


def gist(said):
    """A failed run's message, from where it panicked."""
    lines = said.splitlines()
    start = next((i for i, line in enumerate(lines) if " panicked at " in line), max(len(lines) - 12, 0))
    return "\n".join(f"    {line}" for line in lines[start:start + 12])


def report(ran, failed):
    """Prints how each test did, and says whether all passed."""
    for test, times in ran.items():
        print(f"{test.name}: failed {len(failed[test])} of {times}")
        if failed[test]:
            print(gist(failed[test][0]))
    names = sorted({test.name.rsplit("::", 1)[-1] for test in ran if failed[test]})
    if not names:
        return True
    print("\nWhat fails here on a busy machine will fail for others too. Most often such a test waits for a sign and then checks\n"
          "something that comes true just after it: wait for what you check. If the test is right, the program has the fault.\n"
          f"Try a repair with: python3 engine/tools/repeat_tests.py {' '.join(names)}")
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write(f"failed={' '.join(names)}\n")
    return False


def main():
    ask = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ask.add_argument("names", nargs="*", metavar="NAME")
    ask.add_argument("--base", help="the commit to compare with; otherwise where this branch left origin/main")
    ask.add_argument("--crowd", type=int, default=CROWD, help="how many run at once (%(default)s)")
    asked = ask.parse_args()
    if asked.names:
        names = {name.rsplit("::", 1)[-1] for name in asked.names}
        wanted = {folder: names for folder in packages_with(names)}
    else:
        wanted = changed_tests(asked.base or git("merge-base", "origin/main", "HEAD").strip())
        if not wanted:
            print("This change adds or edits no Rust test.")
            return 0
    tests = find(build(sorted(wanted)), wanted) if wanted else []
    if not tests:
        print("No such test runs on this system.")
        return 2 if asked.names else 0
    return 0 if report(*repeat(tests, asked.crowd)) else 1


if __name__ == "__main__":
    sys.exit(main())
