#!/usr/bin/env python3
"""Which commit a release Mac builds, decided when the Mac comes (rust-v2-release.yml).

GitHub's Macs take most of an hour to come. A release used to ask for its own only once the one before it was out, so a
merged fix waited twice (#5558). Now every push to main asks at once, and whichever Mac comes first builds the newest
engine change on main that isn't released. The other systems' machines come at once, so a push has 15 minutes before it asks for
them, and doesn't ask when a newer one can carry it by then.

  release_mac.py version                 the version HEAD is released as, and the release that already has it
  release_mac.py take --run <this run>   the commit this Mac should build, or nothing
  release_mac.py carried                 whether a newer push's release carries HEAD, so the other systems needn't build it
  release_mac.py wait --run <its run>    until the other systems' builds of that commit have passed

Two Macs that come in the same moment can take the same commit. That costs one Mac, and the second to finish publishes nothing.
"""

import argparse
import json
import os
import re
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
    if any(j["conclusion"] not in (None, "success") for j in its if OTHERS.match(j["name"])):
        return True, "another system's build of it didn't pass"
    return on_a_mac(commit, this_run)


def on_a_mac(commit, this_run=None):
    """As `why_not`, when a Mac other than this run's has this commit, or failed on it."""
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


def recent():
    """The newest pushes to main that release something, newest first."""
    return newest_first(api(f"actions/workflows/{WORKFLOW}/runs?branch=main&event=push&per_page={RECENT}")["workflow_runs"])


def newest_first(pushes):
    return sorted(pushes, key=lambda p: p["created_at"], reverse=True)


def fetch():
    run("git", "fetch", "--quiet", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main")


def carried():
    """Why the other systems needn't build this push, or None. A newer one has everything it has, and a Mac takes the newest.

    It gives way only to one that is out, or that a Mac has or could take now. So the newest of those that weren't built before they
    landed never gives way, and a Mac finds something to release however fast changes land. What a Mac has already is finished."""
    fetch()
    commit = os.environ["GITHUB_SHA"]
    if tag := released(commit):
        return f"it's in {tag}"
    has_it = lambda: (on_a_mac(commit) or (True,))[0] is False
    if has_it():
        return None
    for push in recent():
        if push["head_sha"] == commit:
            return None
        no = why_not(push, None)
        if not no or not no[0]:
            # A Mac says what it has some seconds after it chose. One that chose this before the newer one could be taken has by now.
            time.sleep(60)
            return None if has_it() else f"{push['head_sha'][:9]} carries it"
        print(f"{push['head_sha'][:9]} can't carry it: {no[1]}.", file=sys.stderr)
    return None


def take(this_run):
    """(commit, its run) for the newest push that isn't released, or None. An older one goes only when a newer one can't."""
    pushes = recent()
    # The newest may turn out not to be built ahead, and then it's this Mac's. 25 minutes: over what release_ahead.py waits at most.
    end = time.monotonic() + 25 * 60
    while pushes and (why_not(pushes[0], this_run) or ("", ""))[1] == LOOKING and time.monotonic() < end:
        time.sleep(30)
    # Those it knew of can have given way to one that landed meanwhile: `carried`.
    pushes = newest_first({p["id"]: p for p in [*pushes, *recent()]}.values())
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


def wait(run_id, minutes, pause=20):
    """Until every other system's build of that push has passed. One that failed, or never started, stops the release."""
    end = time.monotonic() + minutes * 60
    while True:
        others = [j for j in jobs(run_id) if OTHERS.match(j["name"])]
        bad = [j["name"] for j in others if j["status"] == "completed" and j["conclusion"] != "success"]
        if bad:
            raise SystemExit(f"::error::{', '.join(bad)} didn't pass in run {run_id}, so this isn't released. The next push is.")
        left = [j["name"] for j in others if j["status"] != "completed"]
        left += sorted(set(CHECKS) - {j["name"] for j in others})
        if not left:
            return
        if time.monotonic() > end:
            raise SystemExit(f"::error::Still waiting for {', '.join(left)} in run {run_id} after {minutes} minutes.")
        time.sleep(pause)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["version", "take", "carried", "wait"])
    parser.add_argument("--run", type=int)
    parser.add_argument("--minutes", type=int, default=45)
    args = parser.parse_args()
    if args.what == "version":
        print(f"version={version('HEAD')}")
        print(f"released={released('HEAD') or ''}")
    elif args.what == "take":
        found = take(args.run)
        print(f"commit={found[0] if found else ''}")
        print(f"run={found[1] if found else ''}")
        print(f"version={version(found[0]) if found else ''}")
    elif args.what == "carried":
        why = carried()
        print(f"Not built for Linux and Windows: {why}." if why else "Nothing newer can carry it yet, so it's built.", file=sys.stderr)
        print(f"carried={'true' if why else 'false'}")
    else:
        wait(args.run, args.minutes)


if __name__ == "__main__":
    main()
