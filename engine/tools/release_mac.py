#!/usr/bin/env python3
"""Which commit a release Mac builds, decided when the Mac comes (rust-v2-release.yml).

GitHub's Macs take most of an hour to come. A release used to ask for its own only once the one before it was out, so a
merged fix waited twice (#5558). Now every push to main asks at once, and whichever Mac comes first builds the newest
engine change on main that isn't released. The merge queue's own run has built that very commit for the other systems, or still is, so
the release takes those programs. A push builds them only when the queue doesn't have them (ourostack/.github#922).

  release_mac.py version                 the version HEAD is released as, and the release that already has it
  release_mac.py queue --commit <c>      the queue's run that has its Linux and Windows programs, or nothing
  release_mac.py take --run <this run>   the commit this Mac should build, or nothing, or the one to build `again`
  release_mac.py wait --run <its run>    until the other systems' builds of that commit have passed. With --commit <it>, also when
                                         the queue has them, and then it says which run, or until a release has it, and says which.
                                         When the queue lost them, it says to build the commit `again`
  release_mac.py fetch --run <the queue's> --commit <c> --to <folder>   those programs, each saying that its commit is on main
  release_mac.py again --commit <c>      starts this workflow on main for a commit whose programs the queue lost, once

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
# Seconds before asking again when GitHub lists nothing. On 2 January 2027 the cleanup of the queue cancelled a landed commit's build,
# which by its code means that GitHub listed no push for it, four minutes after it had (ourostack/.github#922). Slugger, a guess.
ASK_AGAIN = (10, 20, 30, 60)
# Why the queue has no programs of a commit. Only the last two are built again: a check that failed would fail again.
FAILED, CANCELLED, GONE = "it failed in the queue's run", "the queue's run was cancelled", "the queue has no programs of it"


class Lost(Exception):
    """The queue's programs of a commit are gone, and no check of it failed."""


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


def believed(ask, nothing=lambda answer: not answer):
    """The answer, or nothing once GitHub has said that every time."""
    for pause in (*ASK_AGAIN, None):
        answer = ask()
        if pause is None or not nothing(answer):
            return answer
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
    """(the merge queue's own run that has this commit's Linux and Windows programs, or is still making them, None), or (None, why
    there is none). Such a run passed every check a push's own builds do."""
    import release_ahead as ahead  # it imports this file
    runs = api(f"actions/workflows/{WORKFLOW}/runs?head_sha={commit}&event=merge_group&per_page=20")["workflow_runs"]
    why = GONE
    for run in sorted((r for r in runs if r["head_sha"] == commit and r["event"] == "merge_group"), key=lambda r: (r["conclusion"] != "success", r["status"] == "completed")):
        if run["conclusion"] == "success":
            there = {a["name"] for a in api(f"actions/runs/{run['id']}/artifacts?per_page=100")["artifacts"] if not a["expired"]}
            if {f"ahead-{target}-{commit}" for target in ahead.OTHER_TARGETS} <= there:
                return run["id"], None
            continue
        # None is listed until it knows whether there's anything to build.
        ends = {j["conclusion"] for j in jobs(run["id"]) if OTHERS.match(j["name"])}
        if run["status"] != "completed" and ends and ends <= {None, "success"}:
            return run["id"], None
        if run["conclusion"] not in (None, "cancelled") or ends - {None, "success", "cancelled", "skipped"}:
            why = FAILED
        elif ends and why == GONE:
            why = CANCELLED
    return None, why


def surely_the_queues(commit):
    return believed(lambda: the_queues(commit), lambda answer: answer[1] == GONE)


def left_to_the_queue(its):
    """Whether a push decided to build nothing for the other systems. GitHub lists a job that never started under the name in the
    workflow, with `${{ matrix.target }}` still in it."""
    others = [j for j in its if OTHERS.match(j["name"])]
    return bool(others) and all(j["conclusion"] == "skipped" for j in others) and any(j["name"] == NUMBER and j["conclusion"] == "success" for j in its)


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
                    raise Lost(f"{target} can't be fetched from run {run_id}") from error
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
    if left_to_the_queue(its):
        if why := surely_the_queues(commit)[1]:
            return True, why
    elif any(j["conclusion"] not in (None, "success") for j in others):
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


def runs_on_main(event):
    """This workflow's latest, newest first."""
    runs = believed(lambda: api(f"actions/workflows/{WORKFLOW}/runs?branch=main&event={event}&per_page={RECENT}")["workflow_runs"])
    return sorted(runs, key=lambda r: r["created_at"], reverse=True)


def fetch_main():
    run("git", "fetch", "--quiet", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main")


def after_all(commit):
    """What builds a commit whose programs the queue lost: the run of this workflow that was started on main with that commit in it,
    or a newer push's, whose release has it too. A push that failed counts as well: main has its change, and would fail again. None when
    nothing does. What was started builds everything itself, so it never gets here."""
    has_it = lambda r: subprocess.run(["git", "merge-base", "--is-ancestor", commit, r["head_sha"]], capture_output=True).returncode == 0
    # A trial of only the Windows startup runs on main too. It skips its Mac and publishes nothing, so it carries no release.
    releases = lambda r: not any(j["name"] == MAC and j["conclusion"] == "skipped" for j in jobs(r["id"]))
    started = next((r for r in runs_on_main("workflow_dispatch") if has_it(r) and releases(r)), None)
    return started or next((p for p in runs_on_main("push") if p["head_sha"] != commit and p.get("conclusion") != "cancelled" and has_it(p)), None)


def again(commit):
    """Starts this workflow on main for that commit, unless something has it already. When GitHub's answer is lost, it looks whether
    the run is there before it asks again. Two that ask in the same seconds can both start one. Those go one after the other, and the
    second stops when the first has released the commit."""
    for pause in (15, 30, 60, None):
        try:
            fetch_main()
            if tag := released(commit):
                return f"{commit[:9]} is in {tag} already."
            if its := after_all(commit):
                return f"{commit[:9]} is left to run {its['id']}."
            run("gh", "workflow", "run", WORKFLOW, "--repo", os.environ["GITHUB_REPOSITORY"], "--ref", "main")
            return f"{commit[:9]} is built again, with what else is on main now."
        except (subprocess.CalledProcessError, ValueError) as error:
            if pause is None:
                raise
            print(f"{getattr(error, 'stderr', None) or error}; asking again in {pause} s", file=sys.stderr)
            time.sleep(pause)


def take(this_run):
    """(commit, its run) for the newest push that isn't released, or None. An older one goes only when a newer one can't. Without a
    run, it's a commit whose programs the queue lost, for `again`: everything is built anew then, so this Mac's part wouldn't be used."""
    pushes = runs_on_main("push")
    fetch_main()
    # The newest may turn out not to be built ahead, and then it's this Mac's. After 25 minutes it's in a line for machines
    # (`wait`, below), and this Mac, which has come, builds an older one meanwhile.
    end = time.monotonic() + 25 * 60
    while pushes and (why_not(pushes[0], this_run) or ("", ""))[1] == LOOKING and time.monotonic() < end:
        time.sleep(30)
    fetch_main()
    for push in pushes:
        commit = push["head_sha"]
        if tag := released(commit):
            print(f"{commit[:9]} is in {tag}, so nothing older waits either.", file=sys.stderr)
            return None
        no = why_not(push, this_run)
        if not no:
            return commit, push["id"]
        print(f"{commit[:9]}: {no[1]}.", file=sys.stderr)
        if no[1] in (CANCELLED, GONE):
            its = after_all(commit)
            if not its:
                return commit, None
            if its["event"] == "workflow_dispatch" and its["conclusion"] in (None, "success"):
                print(f"Run {its['id']} has it, and everything older.", file=sys.stderr)
                return None
        if not no[0]:
            return None
    return None


def wait(run_id, minutes, commit=None, pause=20):
    """Until every other system's build of that push has passed, or the commit is out in a release. It answers that release, and the
    queue's run when the push left those builds to it. One that failed, or never started, stops the release.

    That's also so when the queue's run fails after its push counted on it. Nothing is built again then: what failed is the same check
    of the same commit, and the next push's release has the change too, as when a push's own builds fail. When that run was cancelled,
    got stuck or lost its programs, nothing says the commit is bad, and it's Lost: `again` has it built after all.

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
        if commit and left_to_the_queue(its):
            queue, why = surely_the_queues(commit)
            if why == FAILED:
                raise SystemExit(f"::error::{commit[:9]} isn't released: {why}. The next push is.")
            if why:
                raise Lost(why)
            print(f"Its Linux and Windows builds are in the queue's run {queue}.", file=sys.stderr)
            run_id, seen, since = queue, None, {}
            continue
        bad = {j["name"]: j["conclusion"] for j in others if j["status"] == "completed" and j["conclusion"] != "success"}
        if queue and bad and set(bad.values()) <= {"cancelled", "skipped"}:
            raise Lost(CANCELLED)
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
        if stuck and queue:
            raise Lost(f"{', '.join(stuck)} in the queue's run {queue} hasn't moved for {minutes} minutes")
        if stuck:
            raise SystemExit(f"::error::Still waiting for {', '.join(stuck)} in run {run_id}, which hasn't moved for {minutes} minutes.")
        # What's in line still has minutes of work ahead, so a slower look holds nothing up, and a long line costs fewer of them.
        time.sleep(60 if in_line else pause)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["version", "queue", "take", "wait", "fetch", "again"])
    parser.add_argument("--run", type=int)
    parser.add_argument("--commit")
    parser.add_argument("--to")
    parser.add_argument("--minutes", type=int, default=STILL)
    args = parser.parse_args()
    if args.what == "version":
        print(f"version={version('HEAD')}")
        print(f"released={released('HEAD') or ''}")
    elif args.what == "queue":
        print(f"queue={the_queues(args.commit)[0] or ''}")
    elif args.what == "take":
        found = take(args.run)
        if found and not found[1]:
            print(f"again={found[0]}")
            found = None
        print(f"commit={found[0] if found else ''}")
        print(f"run={found[1] if found else ''}")
        print(f"version={version(found[0]) if found else ''}")
    elif args.what == "again":
        print(again(args.commit))
    else:
        try:
            if args.what == "fetch":
                fetch(args.run, args.commit, args.to)
            else:
                tag, queue = wait(args.run, args.minutes, args.commit)
                print(f"released={tag or ''}\nqueue={queue or ''}")
        except Lost as why:
            print(f"again={args.commit}")
            print(f"::warning::{args.commit[:9]} isn't released from here, and is built again: {why}.", file=sys.stderr)
            # The steps after `wait` go by what it says. Those after `fetch` would go on with half of the programs.
            return args.what == "fetch"


if __name__ == "__main__":
    sys.exit(main())
