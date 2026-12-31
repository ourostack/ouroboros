#!/usr/bin/env python3
"""Which queued build a Mac tests, decided when the Mac comes (rust-v2-macos.yml).

GitHub's Macs take most of an hour to come, and a build in the merge queue often doesn't live that long: anything that
changes ahead of it starts it again, at the back of the line for a Mac. On 30 December 2026, of 215 jobs that asked for one
in ten hours, 18 passed (#5604). So a build asks for a Mac, and the Mac tests whichever build would land the most by then.

  queue_macos.py work --minutes <n> <command>   tests one build after another in this checkout, until none is left
  queue_macos.py settle --commit <c>            says `rust-v2` passed once both halves of it have
  queue_macos.py ask                            asks for another Mac when a build needs one, and says what a Mac that died left unsaid

A Mac that has come keeps going, because the next test then needs no wait, and little to compile. It stops a test whose build
has left the queue. What it goes by is on GitHub, and it asks each time: nothing is reserved. Two Macs that take the same build
waste one of them.
"""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time

# Run from any other branch, it's a trial: it tests and says what it found under another name, and decides nothing.
TRIAL = not re.match(r"refs/heads/(main$|gh-readonly-queue/)", os.environ.get("GITHUB_REF", ""))
MAC, OTHERS, WHOLE = "rust-v2 on macOS" + (" (trial)" if TRIAL else ""), "rust-v2 on Linux and Windows", "rust-v2"
# A required check that was skipped lets a pull request land too.
PASS = ("SUCCESS", "SKIPPED")
# At most this many pull requests land at once: `max_entries_to_merge` in the queue's settings.
LANDS = 5
# ourostack/.github's merge keeper takes a pull request out of the queue by these words (tools/rearm-merges/own-tests.mjs).
BLAME = "The Mac tests fail with this change"
# How many Macs to have in line at once. Three can be of use to 15 builds, and one more each time a failure is looked into.
IN_LINE = 6
# The tests' temporary files, new for each build. Short, because a Mac's socket paths can't be long.
SCRATCH = "/tmp/queued-build/"
LOOK = 60  # seconds between looks at whether the build being tested is still queued
# Minutes for one build. It took about 38 on 30 December 2026, so one that's still going hangs.
LONGEST = 75
# What the Mac tests are made of. Two builds with the same of these have passed together.
TESTED = ("engine", ".github/workflows/rust-v2.yml", ".github/workflows/rust-v2-macos.yml")


def landed(builds):
    """The place up to which everything can land on the passes there are. The first is main. A pass takes along at most the four
    ahead of it, so one further back lands nothing until the queue gets there."""
    good = 0
    while True:
        near = [i for i in range(good + 1, min(good + LANDS, len(builds) - 1) + 1) if builds[i]["passed_at"] and not builds[i]["out"]]
        if near:
            good = near[-1]
        elif good + 1 < len(builds) and builds[good + 1]["same"] and not builds[good + 1]["out"]:
            good += 1
        else:
            return good


def blamed(builds):
    """The place of a build whose own change fails: it failed both before and after a Mac passed the build just ahead of it. Without
    that, a new Mac image or a registry that's down would take one good change after another out of the queue. Whether the one ahead
    can land doesn't matter, or a chance failure on Linux there would hide this one."""
    return next((i for i in range(1, len(builds)) if builds[i]["failed"] >= 2 and not builds[i]["passed_at"]
                 and builds[i]["failed_at"] < builds[i - 1]["mac_passed_at"] < builds[i]["failed_last"]), None)


def choose(builds):
    """The place of the build to test, or None. builds, main first and then the queue from its front: `same` (as the one ahead,
    for the Mac), `passed_at` (when, or ""), `mac_passed_at` (when a Mac last passed it), `failed` (how often), `failed_at` and
    `failed_last` (when), `failed_lately`, `going` (a Mac has it) and `out` (it can't land, because another required check failed).

    After a failure it looks for the change that did it, halfway between what can land and the failure. It tries a failure
    twice, then the build ahead of it, and then the failure once more, before it blames anybody. One that's `out` is blamed too:
    everything behind it has the same fault.

    Builds with the same engine need one pass between them. The first is tested, or where that one is `out`, one behind it that
    can land."""
    good = landed(builds)
    engines = [[0]]
    for i in range(1, len(builds)):
        engines[-1].append(i) if builds[i]["same"] else engines.append([i])
    left = [e for e in engines[1:] if e[-1] > good and not any(builds[i]["passed_at"] for i in e)]
    stands_for = {}
    for e in left:
        if can := [i for i in e if i > good and not builds[i]["out"]]:
            near = [i for i in can if i <= good + LANDS]
            stands_for[e[0] if e[0] in can else near[-1] if near else can[0]] = e
    bad = next((i for e in left for i in e if i > good and builds[i]["failed"]), None)
    if bad is not None and bad <= good + LANDS:
        passed = max(i for i in range(bad) if not i or builds[i]["mac_passed_at"])
        # First those that can land, and then the ones that can't, which may hold the fault as well.
        between = [i for i in stands_for if i < bad] or [e[0] for e in left if passed < e[0] < bad]
        if between:
            tries = [between[(len(between) - 1) // 2], *between]
        elif builds[bad]["failed"] < 2 or builds[bad - 1]["mac_passed_at"] > builds[bad]["failed_last"]:
            tries = [bad]
        else:
            # When the one ahead fails as well, it's the Macs or something they need. That's tried again after a while.
            tries = [] if blamed(builds) or builds[bad - 1]["failed_lately"] else [bad - 1]
        return next((i for i in tries if not builds[i]["going"]), None)
    # The last build in reach that brings a change of its own. Where a Mac has one already, the next five after it.
    from_here = good
    while from_here < len(builds) - 1:
        reach = [i for i in stands_for if from_here < i <= from_here + LANDS]
        if going := [i for i in reach if any(builds[k]["going"] for k in stands_for[i])]:
            from_here = going[-1]
        elif can := [i for i in reach if not any(builds[k]["failed"] for k in stands_for[i])]:
            return can[-1]
        else:
            from_here += LANDS
    return None


def run(*command, **more):
    return subprocess.run(command, check=True, capture_output=True, text=True, **more).stdout.strip()


def api(path, *more):
    for pause in (5, 15, 30, None):
        try:
            return json.loads(run("gh", "api", path, *more) or "null")
        except (subprocess.CalledProcessError, ValueError) as error:
            if pause is None:
                raise
            print(f"{path[:80]}: {getattr(error, 'stderr', '') or error}; asking again in {pause} s", file=sys.stderr)
            time.sleep(pause)


REPO = lambda: f"repos/{os.environ['GITHUB_REPOSITORY']}"
# Every check of these names on a commit, also the ones a later one replaced. Asked for one by one they'd take most of what a
# workflow's token may ask in an hour. Each is asked for in two ways: suites found by a check's name leave out the checks that
# workflow jobs make, and `main` has more suites than one answer holds. Seen on 31 December 2026 (#5604).
RUNS = "checkRuns(first:20,filterBy:{checkName:%s,checkType:ALL}){nodes{databaseId status conclusion completedAt title externalId}}"
HALVES = ("mac", "others", "whole")


def checks_query():
    names = {half: json.dumps(name) for half, name in zip(HALVES, (MAC, OTHERS, WHOLE))}
    named = " ".join(f"{half}:checkSuites(first:10,filterBy:{{appId:15368,checkName:{name}}}){{nodes{{{half}:{RUNS % name}}}}}" for half, name in names.items())
    return f"{named} any:checkSuites(first:30,filterBy:{{appId:15368}}){{nodes{{{' '.join(f'{half}:{RUNS % name}' for half, name in names.items())}}}}}"


def checks(commit):
    """{half: its checks on this commit, oldest first} from that answer, each once."""
    found = {half: {} for half in HALVES}
    for suites in (*HALVES, "any"):
        for suite in (commit.get(suites) or {"nodes": []})["nodes"]:
            for half in HALVES:
                found[half].update({c["databaseId"]: c for c in (suite.get(half) or {"nodes": []})["nodes"]})
    return {half: [c for _, c in sorted(of.items())] for half, of in found.items()}


QUEUE = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){defaultBranchRef{target{oid ... on Commit{oid %s}}} mergeQueue{entries(first:20){nodes{position state headCommit{oid %s} pullRequest{number}}}}}}"


def commits(just_places=False):
    """main's commit and then each queued build's, front first, as {commit, number, state, mac, others, whole}, each with its checks, oldest first."""
    owner, name = os.environ["GITHUB_REPOSITORY"].split("/")
    asked = "" if just_places else checks_query()
    found = api("graphql", "-f", f"query={QUEUE % (asked, asked)}", "-f", f"owner={owner}", "-f", f"name={name}")["data"]["repository"]
    entries = sorted((found["mergeQueue"] or {"entries": {"nodes": []}})["entries"]["nodes"], key=lambda e: e["position"])
    out = []
    for number, state, commit in [(0, "", found["defaultBranchRef"]["target"]), *((e["pullRequest"]["number"], e["state"], e["headCommit"]) for e in entries if e["headCommit"])]:
        out.append({"number": number, "state": state, "commit": commit["oid"], **checks(commit)})
    return out


def tested(commit):
    """What a Mac would test in this commit. Git's own listing, so a lookup that fails stops here and never reads as "not there"."""
    return run("git", "ls-tree", commit, "--", *TESTED)


def alive(check):
    """Whether the job that wrote this check is still on its Mac."""
    return api(f"{REPO()}/actions/jobs/{check['externalId']}")["status"] != "completed"


def fetch(*oids):
    for pause in (5, 20, None):
        try:
            return run("git", "fetch", "--quiet", "--no-tags", "--filter=blob:none", "origin", *oids)
        except subprocess.CalledProcessError as error:
            if pause is None:
                raise
            print(f"git fetch: {error.stderr}; again in {pause} s", file=sys.stderr)
            time.sleep(pause)


def cant_land(b):
    """Whether another required check failed on this build. GitHub says only that it can't land, and it says so too when the newest
    `rust-v2` is a failure. That one is this tool's own word, so it's left out here."""
    return b["state"] == "UNMERGEABLE" and not any(c["conclusion"] == "FAILURE" for c in b["whole"][-1:])


def read():
    builds, lately = commits(), time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 30 * 60))
    fetch(*(b["commit"] for b in builds))
    ahead = None
    for b in builds:
        b["tested"] = tested(b["commit"])
        b["same"], ahead = b["tested"] == ahead, b["tested"]
        good = [max((c["completedAt"] for c in b[half] if c["conclusion"] in PASS), default="") for half in ("mac", "whole")]
        failures = [c["completedAt"] for c in b["mac"] if c["conclusion"] == "NEUTRAL"]
        last = max(failures, default="")
        b.update(passed_at=max(good), mac_passed_at=good[0], failed=len(failures), failed_at=min(failures, default=""), failed_last=last, failed_lately=last > lately,
                 going=any(c["status"] != "COMPLETED" and alive(c) for c in b["mac"]),
                 out=any(c["conclusion"] not in (None, "SUCCESS") for c in b["others"][-1:]) or cant_land(b))
    return builds


def post(commit, name, status, conclusion=None, title="", summary="", job=None, check=None):
    """Writes a check on this commit, or changes the one given. Answers its id."""
    if name == WHOLE and TRIAL:
        print(f"On main this would say {name} {conclusion} for {commit[:9]}: {title}", file=sys.stderr)
        return None
    fields = [*(["-X", "PATCH"] if check else ["-f", f"head_sha={commit}"]), "-f", f"name={name}", "-f", f"status={status}", "-f", f"output[title]={title}", "-f", f"output[summary]={summary or title}"]
    if conclusion:
        fields += ["-f", f"conclusion={conclusion}"]
    if job:
        fields += ["-f", f"external_id={job}", "-f", f"details_url=https://github.com/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{os.environ['GITHUB_RUN_ID']}/job/{job}"]
    return api(f"{REPO()}/check-runs{f'/{check}' if check else ''}", *fields)["id"]


def this_job():
    jobs = api(f"{REPO()}/actions/runs/{os.environ['GITHUB_RUN_ID']}/attempts/{os.environ['GITHUB_RUN_ATTEMPT']}/jobs?per_page=100")["jobs"]
    return next(j["id"] for j in jobs if j["runner_name"] == os.environ["RUNNER_NAME"] and j["status"] != "completed")


def settle(b, builds):
    """`rust-v2` on one build. It passes when both halves have: Linux and Windows here, and a Mac here or on the same engine."""
    if any(c["conclusion"] in PASS for c in b["whole"]):
        return
    others = b["others"][-1]["conclusion"] if b["others"] else None
    if others not in (None, "SUCCESS"):
        if not b["whole"]:
            post(b["commit"], WHOLE, "completed", "failure", "Linux or Windows didn't pass")
    elif others:
        if found := next((o for o in builds if o["tested"] == b["tested"] and (o["passed_at"] or not o["number"])), None):
            post(b["commit"], WHOLE, "completed", "success", f"Linux and Windows passed, and {'a Mac passed the same engine in the build of #%d' % found['number'] if found['number'] else 'main has the same engine'}")


def reconcile(builds):
    """Says everything that follows from the checks there are. It starts from the checks each time, so one that stopped halfway is
    made good by the next."""
    for b in builds[1:]:
        settle(b, builds)
    place = blamed(builds)
    if place and not any(c["title"] == BLAME for c in builds[place]["whole"]):
        post(builds[place]["commit"], WHOLE, "completed", "failure", BLAME, "They failed twice with it, and passed without it since.")


def failed_tests(log):
    said = re.findall(r"^test (.+?) \.\.\. FAILED$", re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", log), re.M)
    return list(dict.fromkeys(said))[:20]


def show(builds):
    for b in builds:
        print("{} {commit:.9} same={same} passed={passed_at} failed={failed} going={going} out={out}".format(f"#{b['number']}" if b["number"] else "main", **b), file=sys.stderr)


def clean(commit):
    """The checkout as a new Mac would have it, apart from what's compiled."""
    for left in (os.path.join(os.getcwd(), "engine/target/"), SCRATCH):
        subprocess.run(["pkill", "-9", "-f", left], capture_output=True)
    shutil.rmtree(SCRATCH, ignore_errors=True)
    os.makedirs(SCRATCH)
    run("git", "checkout", "--quiet", "--force", "--detach", commit)
    run("git", "clean", "-ffdxq", "-e", "/engine/target")


def test(commit, command, log):
    """Whether the tests passed, or None when the build left the queue meanwhile."""
    clean(commit)
    # What's tested isn't merged yet, so it doesn't get the token that can say what passed.
    alone = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")} | {"TMPDIR": SCRATCH}
    end = time.monotonic() + LONGEST * 60
    with open(log, "w") as out:
        going = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True, env=alone)

        def copy():
            for line in going.stdout:
                out.write(line)
                sys.stdout.write(line)
                sys.stdout.flush()
        reader = threading.Thread(target=copy, daemon=True)
        reader.start()

        def stop():
            os.killpg(going.pid, signal.SIGKILL)
            going.wait()
        while True:
            try:
                going.wait(LOOK)
                break
            except subprocess.TimeoutExpired:
                if time.monotonic() > end:
                    print(f"Still going after {LONGEST} minutes, so it counts as failed.")
                    stop()
                    return False
                try:
                    left = commit not in [b["commit"] for b in commits(just_places=True)]
                except Exception as error:  # GitHub not answering says nothing about the build
                    print(f"couldn't look at the queue: {error}", file=sys.stderr)
                    continue
                if left:
                    stop()
                    return None
        reader.join(30)
    return going.returncode == 0


def work(minutes, command):
    end = time.monotonic() + minutes * 60
    log = os.path.join(os.environ["RUNNER_TEMP"], "tests.log")
    while True:
        builds = read()
        show(builds)
        reconcile(builds)
        place = choose(builds)
        if place is None:
            print("No build needs a Mac now.")
            return
        if time.monotonic() > end:
            print("This Mac's time is up. Another takes the rest.")
            return
        if shutil.disk_usage(".").free < 10 * 2**30:
            shutil.rmtree("engine/target", ignore_errors=True)
        b = builds[place]
        name = f"#{b['number']}" if b["number"] else "main"
        job = this_job()
        check = post(b["commit"], MAC, "in_progress", title="On a Mac now", job=job)
        print(f"::group::{name}, {b['commit']}", flush=True)
        passed = test(b["commit"], command, log)
        print(f"::endgroup::\n{name}, {b['commit'][:9]}: {'left the queue' if passed is None else 'passed' if passed else 'failed'}", flush=True)
        if passed is None:
            post(b["commit"], MAC, "completed", "cancelled", "The build left the queue", check=check)
        elif passed:
            post(b["commit"], MAC, "completed", "success", "Passed", check=check, job=job)
        else:
            # Neutral, because it can be another build's fault, or chance. `reconcile` names the one that's to blame.
            with open(log, errors="replace") as said:
                what = "\n".join(f"- `{t}`" for t in failed_tests(said.read()))
            post(b["commit"], MAC, "completed", "neutral", "Failed, cause not known yet", what, check=check, job=job)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["work", "settle", "ask"])
    parser.add_argument("--commit")
    parser.add_argument("--minutes", type=int, default=240)
    parser.add_argument("command", nargs="*")
    args = parser.parse_args()
    if args.what == "work":
        return work(args.minutes, args.command)
    builds = read()
    show(builds)
    if args.what == "settle":
        for b in builds:
            if b["commit"] == args.commit:
                settle(b, builds)
    else:
        reconcile(builds)
        in_line = sum(api(f"{REPO()}/actions/workflows/rust-v2-macos.yml/runs?status={status}&per_page=1")["total_count"] for status in ("queued", "pending"))
        needed = choose(builds) is not None and in_line < IN_LINE
        print(f"{in_line} in line for a Mac, {'one more asked for' if needed else 'no more needed'}.")
        if needed:
            run("gh", "workflow", "run", "rust-v2-macos.yml", "--repo", os.environ["GITHUB_REPOSITORY"], "--ref", os.environ["ASK_FROM"])


if __name__ == "__main__":
    main()
