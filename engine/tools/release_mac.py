#!/usr/bin/env python3
"""Which commit a release Mac builds, decided when the Mac comes (rust-v2-release.yml).

GitHub's Macs take most of an hour to come. A release used to ask for its own only once the one before it was out, so a
merged fix waited twice (#5558). Now every push to main asks at once, and whichever Mac comes first builds the newest
engine change on main that isn't released. The merge queue's own run has built that very commit for the other systems, or still is, so
the release takes those programs. A push builds them only when the queue doesn't have them (ourostack/.github#922).

  release_mac.py version                 the version HEAD is released as, and the release that already has it
  release_mac.py queue --commit <c>      the queue's run that has its Linux and Windows programs, or nothing
  release_mac.py take --run <this run>   the commit this Mac should build, or nothing
  release_mac.py wait --run <its run>    until the other systems' builds of that commit have passed. With --commit <it>, also when
                                         the queue has them, and then it says which run, or until a release has it, and says which
  release_mac.py fetch --run <the queue's> --commit <c> --to <folder>   those programs, each saying that its commit is on main

Two Macs that come in the same moment can take the same commit. That costs one Mac, and the second to finish publishes nothing.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time

WORKFLOW = "rust-v2-release.yml"
MAC, RELEASE = "build (macOS)", "checksums, provenance & release"
# Publishes this push's release if it was built before it landed: release_ahead.py.
LOOKING = "it may have been built before it landed, and that's being looked at"
AHEAD, NUMBER = "publish what was built ahead", "resolve release version"
OTHERS = re.compile(r"^(build|check|container) \((?!macOS)")
# GitHub lists a job only once the jobs it needs have ended, so until then these are missing and not passed.
CHECKS = tuple(f"check ({target})" for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-pc-windows-msvc"))
TAG = re.compile(r"v2-(\d+)\.(\d+)\.(\d+)")
# How many pushes back it looks: Slugger, 30 December 2026, #5558. The busiest hours that day had about ten.
RECENT = 30
# Minutes in which nothing moves before `wait` gives up. GitHub ends each of those jobs at 30 or sooner, so after this one is lost.
STILL = 45
# The release before this numbering began. Moving it would number a commit twice.
COUNTS_FROM = "v2-2.0.66"


def run(*command):
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout.strip()


def api(path):
    """GitHub's answer. A try that fails is made again, because a lost answer would waste the Mac."""
    for pause in (5, 15, 30, None):
        try:
            return json.loads(run("gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"))
        except (subprocess.CalledProcessError, ValueError) as error:
            if pause is None:
                raise
            print(f"{path}: {getattr(error, 'stderr', '') or error}; asking again in {pause} s", file=sys.stderr)
            time.sleep(pause)


def version(commit):
    """The number counts the commits since one fixed release, so each commit on main has its own, a later one always has a higher
    one, and builds made at different times agree on it."""
    major, minor, patch = map(int, TAG.fullmatch(COUNTS_FROM).groups())
    return f"v2-{major}.{minor}.{patch + int(run('git', 'rev-list', '--count', f'{COUNTS_FROM}..{commit}'))}"


def released(commit):
    """The release that already has this commit, or None."""
    return next(iter(run("git", "tag", "--list", "v2-*", "--contains", commit).split()), None)


def jobs(run_id):
    return api(f"actions/runs/{run_id}/jobs?per_page=100")["jobs"]


def took(commit):
    """The runs whose Mac took this commit."""
    return [a["workflow_run"]["id"] for a in api(f"actions/artifacts?name=mac-takes-{commit}&per_page=100")["artifacts"]]


def the_queues(commit):
    """The merge queue's own run that has this commit's Linux and Windows programs, or is still making them. None when nothing says it
    is, when anything in it failed or was cancelled, and when its programs are gone. It passed every check a push's own builds do."""
    import release_ahead as ahead  # it imports this file
    found = ahead.from_the_queue(commit)
    if not found:
        return None
    run_id, passed = found
    if passed:
        there = {a["name"] for a in api(f"actions/runs/{run_id}/artifacts?per_page=100")["artifacts"] if not a["expired"]}
        has_them = {f"ahead-{target}-{commit}" for target in ahead.OTHER_TARGETS} <= there
    else:
        # None is listed until it knows whether there's anything to build.
        others = [j for j in jobs(run_id) if OTHERS.match(j["name"])]
        has_them = bool(others) and all(j["conclusion"] in (None, "success") for j in others)
    return run_id if has_them else None


def left_to_the_queue(others):
    """Whether a push built nothing for the other systems. GitHub lists a job that never started under the name in the workflow, with
    `${{ matrix.target }}` still in it."""
    return bool(others) and all(j["conclusion"] == "skipped" for j in others)


def fetch(run_id, commit, folder):
    """The queue's programs of this commit, a folder for each system, checked and stamped by the code that does it for a release that was
    ready when it landed."""
    import release_ahead as ahead
    for target in ahead.OTHER_TARGETS:
        there = os.path.join(folder, target)
        for pause in (5, 15, 30, None):
            try:
                ahead.fetch(run_id, f"ahead-{target}-{commit}", there)
                break
            except subprocess.CalledProcessError as error:
                if pause is None:
                    raise
                print(f"{target}: {error.stderr or error}; asking again in {pause} s", file=sys.stderr)
                shutil.rmtree(there, ignore_errors=True)
                time.sleep(pause)
    ahead.MAC_TARGETS = ()  # those come from the Mac that took the commit, and say so already
    ahead.stamp_all(folder, commit, run("git", "rev-parse", "refs/remotes/origin/main"), version(commit))


def why_not(push, this_run):
    """Why this push shouldn't be built here, as (whether an older one might, the reason), or None to build it."""
    commit = push["head_sha"]
    # This run's own steps would build it, without a check that commit adds. Its own Mac comes later.
    if subprocess.run(["git", "diff", "--quiet", os.environ["GITHUB_SHA"], commit, "--", f".github/workflows/{WORKFLOW}", "engine/tools/release_mac.py"]).returncode:
        return True, "it's released another way than this run knows"
    its = jobs(push["id"])
    if push.get("conclusion") == "cancelled":
        return True, "its run was cancelled"
    ends = {j["name"]: j["conclusion"] for j in its}
    if not ends.get(AHEAD) or ends[AHEAD] == "success" and NUMBER not in ends:
        return True, LOOKING
    if ends[AHEAD] == "success" and ends[NUMBER] == "skipped":
        return False, "it was built before it landed, and is published"
    others = [j for j in its if OTHERS.match(j["name"])]
    if not the_queues(commit) if left_to_the_queue(others) else any(j["conclusion"] not in (None, "success") for j in others):
        return True, "another system's build of it didn't pass"
    for other in took(commit):
        ends = {j["name"]: j for j in jobs(other)}
        mac, release = ends.get(MAC), ends.get(RELEASE)
        if other == this_run or not mac:
            continue
        if mac["conclusion"] == "failure":
            return True, f"it failed on another Mac, in run {other}"
        if mac["conclusion"] in (None, "success") and not (release and release["conclusion"] not in (None, "success")):
            return False, f"another Mac has it, in run {other}"
    return None


def take(this_run):
    """(commit, its run) for the newest push that isn't released, or None. An older one goes only when a newer one can't."""
    pushes = api(f"actions/workflows/{WORKFLOW}/runs?branch=main&event=push&per_page={RECENT}")["workflow_runs"]
    fetch = lambda: run("git", "fetch", "--quiet", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main")
    fetch()
    pushes.sort(key=lambda p: p["created_at"], reverse=True)
    # The newest may turn out not to be built ahead, and then it's this Mac's. After 25 minutes it's in a line for machines
    # (`wait`, below), and this Mac, which has come, builds an older one meanwhile.
    end = time.monotonic() + 25 * 60
    while pushes and (why_not(pushes[0], this_run) or ("", ""))[1] == LOOKING and time.monotonic() < end:
        time.sleep(30)
    fetch()
    for push in pushes:
        commit = push["head_sha"]
        if tag := released(commit):
            print(f"{commit[:9]} is in {tag}, so nothing older waits either.", file=sys.stderr)
            return None
        no = why_not(push, this_run)
        if not no:
            return commit, push["id"]
        print(f"{commit[:9]}: {no[1]}.", file=sys.stderr)
        if not no[0]:
            return None
    return None


def wait(run_id, minutes, commit=None, pause=20):
    """Until every other system's build of that push has passed, or the commit is out in a release. It answers that release, and the
    queue's run when the push left those builds to it. One that failed, or never started, stops the release.

    That's also so when the queue's run fails after its push counted on it. Nothing is built again then: what failed is the same check
    of the same commit, and the next push's release has the change too, as when a push's own builds fail. Of the 19 pushes on 2 January
    2027 that had such a run, 16 had passed by 16:45 UTC and 3 were still going.

    Time in a line for a machine doesn't count. It did, and on 2 January 2027 two finished Mac builds were thrown away for
    checks that passed 10 and 13 minutes later. The minutes are for a job that runs without ending, or that isn't
    listed though nothing waits in line and nothing starts or ends."""
    queue, seen, since = None, None, {}
    while True:
        if commit:
            # A try that fails is made again at the next look.
            subprocess.run(["git", "fetch", "--quiet", "origin", "refs/tags/v2-*:refs/tags/v2-*"])
            if tag := released(commit):
                print(f"{commit[:9]} is in {tag} already.", file=sys.stderr)
                return tag, None
        its = jobs(run_id)
        others = [j for j in its if OTHERS.match(j["name"])]
        if commit and left_to_the_queue(others):
            queue = the_queues(commit)
            if not queue:
                raise SystemExit(f"::error::The queue's run doesn't have {commit[:9]}'s Linux and Windows programs any more, or didn't pass, so this isn't released. The next push is.")
            print(f"Its Linux and Windows builds are in the queue's run {queue}.", file=sys.stderr)
            run_id, seen, since = queue, None, {}
            continue
        bad = [j["name"] for j in others if j["status"] == "completed" and j["conclusion"] != "success"]
        if bad:
            raise SystemExit(f"::error::{', '.join(bad)} didn't pass in run {run_id}, so this isn't released. The next push is.")
        left = [j["name"] for j in others if j["status"] != "completed"]
        left += sorted(set(CHECKS) - {j["name"] for j in others})
        if not left:
            return None, queue
        # The others are listed once their version is known, and that job stands in a line too.
        now, at = {j["name"]: j["status"] for j in its if j["name"] == NUMBER or OTHERS.match(j["name"])}, time.monotonic()
        in_line = {name for name, status in now.items() if status not in ("in_progress", "completed")}
        for name in left:
            if name in in_line or seen is None or now.get(name) != seen.get(name) or name not in now and (in_line or now != seen):
                since[name] = at
        seen = now
        stuck = [name for name in left if at - since[name] > minutes * 60]
        if stuck:
            raise SystemExit(f"::error::Still waiting for {', '.join(stuck)} in run {run_id}, which hasn't moved for {minutes} minutes.")
        # What's in line still has minutes of work ahead, so a slower look holds nothing up, and a long line costs fewer of them.
        time.sleep(60 if in_line else pause)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["version", "queue", "take", "wait", "fetch"])
    parser.add_argument("--run", type=int)
    parser.add_argument("--commit")
    parser.add_argument("--to")
    parser.add_argument("--minutes", type=int, default=STILL)
    args = parser.parse_args()
    if args.what == "version":
        print(f"version={version('HEAD')}")
        print(f"released={released('HEAD') or ''}")
    elif args.what == "queue":
        print(f"queue={the_queues(args.commit) or ''}")
    elif args.what == "take":
        found = take(args.run)
        print(f"commit={found[0] if found else ''}")
        print(f"run={found[1] if found else ''}")
        print(f"version={version(found[0]) if found else ''}")
    elif args.what == "fetch":
        fetch(args.run, args.commit, args.to)
    else:
        tag, queue = wait(args.run, args.minutes, args.commit)
        print(f"released={tag or ''}\nqueue={queue or ''}")


if __name__ == "__main__":
    main()
