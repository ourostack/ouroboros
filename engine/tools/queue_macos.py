#!/usr/bin/env python3
"""Which queued build a Mac tests, decided when the Mac comes (rust-v2-macos.yml).

GitHub's Macs take most of an hour to come, and a build in the merge queue often doesn't live that long: anything that
changes ahead of it starts it again, at the back of the line for a Mac. On 30 December 2026, of 215 jobs that asked for one
in ten hours, 18 passed (#5604). So a build asks for a Mac, and the Mac tests whichever build would land the most by then.

  queue_macos.py work --minutes <n> <command>   tests one piece after another in this checkout, and waits for more
  queue_macos.py settle --commit <c>            says `rust-v2` passed once both halves of it have
  queue_macos.py ask                            asks for another Mac when a build needs one, says what a Mac that died left unsaid,
                                                and ends releases that wait for a Mac they could only waste

One build's tests are cut into pieces (PIECES), and each Mac takes a piece, so a build takes minutes and not half an hour. It has
passed when every piece has. queue_macos_tests.sh says what's in a piece.

A Mac that has come keeps going, because the next test then needs no wait, and little to compile. With nothing to test it waits for
the next build, as long as no more than one build's worth of Macs do. A Mac that is new, or had to make room, compiles first and
takes a piece after that, so a Mac that is ready can take it meanwhile. It stops a test whose build has left the queue. What it goes by is on GitHub, and it asks each time: nothing is reserved. Two Macs that take the same
piece waste one of them.
"""

import argparse
import calendar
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
# A piece has a name of its own: a Mac that still runs the tool from before there were pieces takes a pass by the old name for all of it.
MAC, OTHERS, WHOLE = "rust-v2 on macOS, in pieces" + (" (trial)" if TRIAL else ""), "rust-v2 on Linux and Windows", "rust-v2"
# A required check that was skipped lets a pull request land too.
PASS = ("SUCCESS", "SKIPPED")
# At most this many pull requests land at once: `max_entries_to_merge` in the queue's settings.
LANDS = 15
# ourostack/.github's merge keeper takes a pull request out of the queue by these words (tools/rearm-merges/own-tests.mjs).
BLAME = "The Mac tests fail with this change"
# How many pieces one build's tests are cut into. On 31 December 2026 they ran 32 minutes on one Mac, and the slowest single test took
# under two (#5604). With 8, the one with the most to do still took 642 to 709 seconds on 2 January 2027, and each has to stay
# under ten minutes (#6323). Each more piece compiles it all once more, 2.5 to 4.5 minutes.
PIECES = 10
# How many Macs to have in line at once: one for each piece of the three builds that can be of use to 15.
IN_LINE = 3 * PIECES
# The tests' temporary files, new for each build. Short, because a Mac's socket paths can't be long.
SCRATCH = "/tmp/queued-build/"
STAYS = 240  # minutes a Mac goes on taking pieces
LOOK = 60  # seconds between looks at whether the build being tested is still queued
WAIT = 30  # seconds between looks at whether the queue changed, for a Mac with nothing to test
LOOK_ANYWAY = 90  # and between full looks, which cost more of what a workflow may ask GitHub in an hour
# Minutes for one piece. The whole took about 38 on 30 December 2026, so a piece that's still going hangs.
LONGEST = 40
RELEASES, MAC_RELEASE = "rust-v2-release.yml", "build (macOS)"
# What a release compares before it builds a commit newer than its own: `why_not` in release_mac.py.
ITS_WAY = (f".github/workflows/{RELEASES}", "engine/tools/release_mac.py")
# What the Mac tests are made of. Two builds with the same of these have passed together.
TESTED = ("engine", ".github/workflows/rust-v2.yml", ".github/workflows/rust-v2-macos.yml")


def landed(builds):
    """The place up to which everything can land on the passes there are. The first is main. A pass takes along those
    ahead of it, up to LANDS in all, so one further back lands nothing until the queue gets there."""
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
    `failed_last` (when its first ended, and when its last began), `failed_until` (when its last ended), `failed_lately`, `going` (a Mac has it) and `out` (it can't land, because another required check failed).

    After a failure it looks for the change that did it, halfway between what can land and the failure. It tries a failure
    twice, then the build ahead of it, and then the failure once more, before it blames anybody. `pick` runs the second and third
    of those together. One that's `out` is blamed too: everything behind it has the same fault.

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
            # A failure from before this one's last ended doesn't count for that: it can be from the same short outage.
            ahead = builds[bad - 1]
            tries = [] if blamed(builds) or ahead["failed_lately"] and ahead["failed_last"] >= builds[bad]["failed_until"] else [bad - 1]
        return next((i for i in tries if not builds[i]["going"]), None)
    # The last build in reach that brings a change of its own. Where a Mac has one already, the next ones after it.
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


def view(builds, piece):
    """The queue as one piece sees it, for `choose` and `blamed`."""
    return [{**b, **b["pieces"][piece], "passed_at": max(b["said_at"], b["pieces"][piece]["mac_passed_at"])} for b in builds]


def pick(builds):
    """The (place, piece) to test, or None. A build lands only when all its pieces have passed, so what's begun is finished first.

    A piece that failed is tried once more at once: that takes minutes, and most failures are chance. Where the build just ahead would
    be next, another Mac tries that meanwhile, which saves a round when the change is at fault (#6537). It starts after the second try has,
    so blaming still takes a third, unless the Mac with the second died. When it fails again, the pieces
    that failed look for the change that did it, as `choose` does, and the others wait for a build those have passed."""
    views, good = [view(builds, k) for k in range(PIECES)], landed(builds)
    reach = range(good + 1, min(good + LANDS, len(builds) - 1) + 1)
    engine, engines = [], 0
    for i, b in enumerate(builds):
        engines += i > 0 and not b["same"]
        engine.append(engines)
    alike = lambda i: [j for j in range(len(builds)) if engine[j] == engine[i]]
    passed = lambda i, k: any(views[k][j]["passed_at"] for j in alike(i))
    going = lambda i, k: any(views[k][j]["going"] for j in alike(i))
    # When a later one passed the piece, that one can take this along, so a failure here holds nothing up.
    settled = lambda i, k: passed(i, k) or views[k][i]["failed"] and any(passed(j, k) and not builds[j]["out"] for j in reach if j > i)
    failed = lambda i, k: 0 if settled(i, k) else views[k][i]["failed"]
    for i in reach:
        for k in range(PIECES):
            if failed(i, k) == 1 and not going(i, k) and not builds[i]["out"]:
                return i, k
    for i in reach:
        for k in range(PIECES):
            piece = builds[i]["pieces"][k]
            if failed(i, k) == 1 and piece["going"] and not piece.get("planned") and not builds[i]["same"] and not builds[i]["out"]:
                again = {**views[k][i], "failed": 2, "failed_last": views[k][i]["failed_at"]}
                if choose([*views[k][:i], again, *views[k][i + 1:]]) == i - 1:
                    return i - 1, k
    broken = next((i for i in reach if any(failed(i, k) > (0 if builds[i]["out"] else 1) for k in range(PIECES))), None)
    culprits = [k for k in range(PIECES) if broken is not None and failed(broken, k)]
    begun = []
    for i in reach:
        if builds[i]["out"] or broken is not None and (i >= broken or not all(passed(i, k) for k in culprits)):
            continue
        busy = [k for k in range(PIECES) if settled(i, k) or going(i, k) or failed(i, k)]
        if busy and len(busy) < PIECES:
            begun.append((len(busy), i, next(k for k in range(PIECES) if k not in busy)))
    if begun:
        return max(begun)[1:]
    options = [(place, k) for k in culprits or range(PIECES) if (place := choose(views[k])) is not None]
    return min(options, default=None)


def picks(builds, most):
    """What the next so many Macs would each test, in order."""
    builds, found = [{**b, "pieces": [dict(p) for p in b["pieces"]]} for b in builds], []
    while len(found) < most and (one := pick(builds)):
        builds[one[0]]["pieces"][one[1]].update(going=True, planned=True)  # no Mac has it yet
        found.append(one)
    return found


def at_fault(builds):
    """The place of a build whose own change fails a piece: see `blamed`."""
    found = [(i, k) for k in range(PIECES) if (i := blamed(view(builds, k))) is not None]
    return min((i for i, k in found if not any(o["tested"] == builds[i]["tested"] and o["pieces"][k]["mac_passed_at"] for o in builds)), default=None)


def run(*command, **more):
    return subprocess.run(command, check=True, capture_output=True, text=True, timeout=600, **more).stdout.strip()


def api(path, *more):
    for pause in (5, 15, 30, None):
        try:
            return json.loads(run("gh", "api", path, *more) or "null")
        except (subprocess.SubprocessError, ValueError) as error:
            if pause is None:
                raise
            print(f"{path[:80]}: {getattr(error, 'stderr', '') or error}; asking again in {pause} s", file=sys.stderr)
            time.sleep(pause)


REPO = lambda: f"repos/{os.environ['GITHUB_REPOSITORY']}"
# Every check of these names on a commit, also the ones a later one replaced. Asked for one by one they'd take most of what a
# workflow's token may ask in an hour. The two this tool writes are found by their name. Suites found by a check's name leave out the
# checks that workflow jobs make, so that half is looked for in all of a build's suites. Seen on 31 December 2026 (#5604).
RUNS = "checkRuns(first:60,filterBy:{checkName:%s,checkType:ALL}){nodes{databaseId status conclusion startedAt completedAt title externalId}}"
HALVES = ("mac", "others", "whole")


def checks_query():
    names = {half: json.dumps(name) for half, name in zip(HALVES, (MAC, OTHERS, WHOLE))}
    named = " ".join(f"{half}:checkSuites(first:10,filterBy:{{appId:15368,checkName:{names[half]}}}){{nodes{{{half}:{RUNS % names[half]}}}}}" for half in ("mac", "whole"))
    return f"{named} any:checkSuites(first:30,filterBy:{{appId:15368}}){{nodes{{others:{RUNS % names['others']}}}}}"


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


# The name of a run that tests this many pieces (`run-name` in rust-v2-macos.yml). Macs that came before it changed aren't counted.
TITLE = f"a Mac for the merge queue, {PIECES} pieces"


def macs(status, branch=None):
    """The runs that have a Mac now, or wait for one."""
    branch = branch or os.environ.get("ASK_FROM") or os.environ["GITHUB_REF_NAME"]
    runs = api(f"{REPO()}/actions/workflows/rust-v2-macos.yml/runs?status={status}&event=workflow_dispatch&branch={branch}&per_page=100")["workflow_runs"]
    return [r for r in runs if r["display_title"] == TITLE]


def own_title():
    return api(f"{REPO()}/actions/runs/{os.environ['GITHUB_RUN_ID']}")["display_title"]


def run_of(check):
    return (check["externalId"] or "").split(":")[0]


def of_piece(checks, piece):
    """The checks that speak for this piece. One that counts another number of pieces, from before that changed, says nothing."""
    return [c for c in checks if (c["externalId"] or "").partition(":")[2] == f"{piece + 1}/{PIECES}"]


def fetch(*oids):
    for pause in (5, 20, None):
        try:
            return run("git", "fetch", "--quiet", "--no-tags", "--filter=blob:none", "origin", *oids)
        except subprocess.SubprocessError as error:
            if pause is None:
                raise
            print(f"git fetch: {getattr(error, 'stderr', '') or error}; again in {pause} s", file=sys.stderr)
            time.sleep(pause)


def cant_land(b):
    """Whether another required check failed on this build. GitHub says only that it can't land, and it says so too when the newest
    `rust-v2` is a failure. That one is this tool's own word, so it's left out here."""
    return b["state"] == "UNMERGEABLE" and not any(c["conclusion"] == "FAILURE" for c in b["whole"][-1:])


def read():
    builds, lately = commits(), time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 30 * 60))
    fetch(*(b["commit"] for b in builds))
    ahead, here = None, {str(r["id"]) for r in macs("in_progress")}
    # Past the time one piece may take, its Mac hangs, so another may have the piece.
    hangs = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - (LONGEST + 15) * 60))
    # A Mac does one thing at a time, so only its newest check can be going. An older one that never ended was written twice.
    newest = {}
    for c in (c for b in builds for c in b["mac"]):
        newest[run_of(c)] = max(newest.get(run_of(c), 0), c["databaseId"])
    for b in builds:
        b["tested"] = tested(b["commit"])
        b["same"], ahead = b["tested"] == ahead, b["tested"]
        b["said_at"] = max((c["completedAt"] for c in b["whole"] if c["conclusion"] in PASS), default="")
        b["pieces"] = []
        for k in range(PIECES):
            own = of_piece(b["mac"], k)
            failures = [c for c in own if c["conclusion"] == "NEUTRAL"]
            last = max((c["completedAt"] for c in failures), default="")
            b["pieces"].append({"mac_passed_at": max((c["completedAt"] for c in own if c["conclusion"] in PASS), default=""), "failed": len(failures), "failed_at": min((c["completedAt"] for c in failures), default=""),
                                # From its start: one that began before the build ahead passed says nothing about what that pass shows.
                                "failed_last": max((c["startedAt"] for c in failures), default=""), "failed_until": last, "failed_lately": last > lately,
                                "going": any(c["status"] != "COMPLETED" and run_of(c) in here and c["databaseId"] == newest[run_of(c)] and c["startedAt"] > hangs for c in own)})
        b["out"] = any(c["conclusion"] not in (None, "SUCCESS") for c in b["others"][-1:]) or cant_land(b)
    return whole(builds)


def whole(builds):
    """Adds `passed_at`: when the last piece passed, each on this build or on one with the same engine."""
    for b in builds:
        parts = [max(o["pieces"][k]["mac_passed_at"] for o in builds if o["tested"] == b["tested"]) for k in range(PIECES)]
        b["passed_at"] = b["said_at"] or (max(parts) if all(parts) else "")
    return builds


def post(commit, name, status, conclusion=None, title="", summary="", job=None, check=None, piece=""):
    """Writes a check on this commit, or changes the one given. Answers its id."""
    if name == WHOLE and TRIAL:
        print(f"On main this would say {name} {conclusion} for {commit[:9]}: {title}", file=sys.stderr)
        return None
    fields = [*(["-X", "PATCH"] if check else ["-f", f"head_sha={commit}"]), "-f", f"name={name}", "-f", f"status={status}", "-f", f"output[title]={title}", "-f", f"output[summary]={summary or title}"]
    if not check:
        fields += ["-f", f"started_at={time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}"]
    if conclusion:
        fields += ["-f", f"conclusion={conclusion}"]
    if job:
        fields += ["-f", f"external_id={os.environ['GITHUB_RUN_ID']}{piece}", "-f", f"details_url=https://github.com/{os.environ['GITHUB_REPOSITORY']}/actions/runs/{os.environ['GITHUB_RUN_ID']}/job/{job}"]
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
            post(b["commit"], WHOLE, "completed", "success", f"Linux and Windows passed, and {'Macs passed all of the same engine' if found['number'] else 'main has the same engine'}")


def reconcile(builds):
    """Says everything that follows from the checks there are. It starts from the checks each time, so one that stopped halfway is
    made good by the next."""
    for b in builds[1:]:
        settle(b, builds)
    place = at_fault(builds)
    if place and not any(c["title"] == BLAME for c in builds[place]["whole"]):
        post(builds[place]["commit"], WHOLE, "completed", "failure", BLAME, "They failed twice with it, and passed without it since.")


def failed_tests(log):
    """Their names, as `cargo test`, cargo-nextest and the lived-in gate say them."""
    said = re.findall(r"^\[lived-in\] (error: .+|scenario \w+: FAIL .+)$|^test (.+?) \.\.\. FAILED$|^ *(?:TRY \d+ )?(?:FAIL|SIGABRT|SIGKILL|SIGSEGV|TIMEOUT|LEAK-FAIL) \[.+?\] (?:\([ \d/]+\) )?\S+ (.+)$", re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", log), re.M)
    return list(dict.fromkeys(next(filter(None, names)) for names in said))[:20]


def show(builds):
    """A line for each build. Its pieces, one letter each: P passed, f failed, g a Mac has it, . nothing yet."""
    for b in builds:
        pieces = "".join("P" if p["mac_passed_at"] else "g" if p["going"] else "f" if p["failed"] else "." for p in b["pieces"])
        print("{} {commit:.9} same={same} pieces={} passed={passed_at} out={out}".format(f"#{b['number']}" if b["number"] else "main", pieces, **b), file=sys.stderr)


def clean(commit):
    """The checkout as a new Mac would have it, apart from what's compiled."""
    for left in (os.path.join(os.getcwd(), "engine/target/"), SCRATCH):
        subprocess.run(["pkill", "-9", "-f", left], capture_output=True)
    # A test that was stopped halfway can leave a folder nobody may write in.
    subprocess.run(["chmod", "-R", "u+rwX", SCRATCH], capture_output=True)
    shutil.rmtree(SCRATCH, ignore_errors=True)
    os.makedirs(SCRATCH, exist_ok=True)
    run("git", "checkout", "--quiet", "--force", "--detach", commit)
    run("git", "clean", "-ffdxq", "-e", "/engine/target")


def test(commit, command, log, piece):
    """Whether the tests passed, or None when the build left the queue meanwhile."""
    # What's tested isn't merged yet, so it doesn't get the token that can say what passed.
    alone = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")} | {"TMPDIR": SCRATCH, "PIECE": piece}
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


def share(builds, awake):
    """What this Mac tests next, or None, and whether it's worth staying. The Macs with nothing to test each take the first piece left,
    longest here first, so those that look at the same moment don't take the same one. One that has just finished (`awake`) also takes
    a piece meant for one that may be asleep, and so does one that has waited a full look for it to be taken. No Mac tries again what it failed itself, so two failures are never one bad Mac's."""
    me = os.environ["GITHUB_RUN_ID"]
    going = {run_of(c) for b in builds for c in b["mac"] if c["status"] != "COMPLETED"}
    idle = sorted({str(r["id"]) for r in macs("in_progress")} - going | {me}, key=int)
    left = picks(builds, IN_LINE)
    can = lambda mac, one: not any(c["conclusion"] == "NEUTRAL" and c["externalId"] == f"{mac}:{one[1] + 1}/{PIECES}" for c in builds[one[0]]["mac"])
    first = next((one for one in left if can(me, one)), None)
    for mac in idle:
        found = next((one for one in left if can(mac, one)), None)
        if mac == me:
            # One build's worth of Macs waits for the next. Those that came last have the most time left.
            return found or (first if awake else None), len(idle) - idle.index(me) <= PIECES
        if found:
            left.remove(found)


def insist(what, *args, **more):
    """Does it however long GitHub doesn't answer: a Mac took most of an hour to come, and its answer took minutes."""
    while True:
        try:
            return what(*args, **more)
        except Exception as error:
            print(f"{what.__name__}: {error}; again in {LOOK_ANYWAY} s", file=sys.stderr)
            time.sleep(LOOK_ANYWAY)


def look(awake):
    builds = read()
    reconcile(builds)
    return builds, *share(builds, awake)


def wait(builds):
    """Until the queue changes, or it's time for a full look. Answers whether that time passed with nothing new."""
    places, until = [b["commit"] for b in builds], time.monotonic() + LOOK_ANYWAY
    while time.monotonic() < until:
        time.sleep(WAIT)
        try:
            if [b["commit"] for b in commits(just_places=True)] != places:
                return False
        except Exception as error:
            print(f"couldn't look at the queue: {error}", file=sys.stderr)
    return True


def make_ready(commit):
    for left in (3, 2, 1, 0):
        try:
            clean(commit)
            return
        except (OSError, subprocess.SubprocessError) as error:
            print(f"couldn't get this Mac ready: {getattr(error, 'stderr', '') or error}", file=sys.stderr)
            if not left:  # this run ends, so its piece is free for another
                raise
            time.sleep(20)


def work(minutes, command):
    # A run asked for before this tool cut builds into pieces has main's newest tool, but the steps it was asked for with.
    if not shutil.which("cargo-nextest"):
        print("This run came from before builds were tested in pieces, so another Mac takes them.")
        return
    # Asked for before PIECES changed, it has the new tool and the old name, so no other Mac counts it: it would take a piece another
    # already has, and never leave. `ask` doesn't count it either, so one with the new name is on its way.
    if insist(own_title) != TITLE:
        print("This run was asked for when builds were cut into another number of pieces, so another Mac takes them.")
        return
    end = time.monotonic() + minutes * 60
    log = os.path.join(os.environ["RUNNER_TEMP"], "tests.log")
    awake = compiled = just_compiled = False
    while True:
        builds, found, stay = insist(look, awake)
        if time.monotonic() > end:
            print("This Mac's time is up. Another takes the rest.")
            return
        awake = False
        if not found:
            if not stay:
                print("Nothing needs this Mac now.")
                return
            awake = wait(builds)
            continue
        show(builds)
        # Not straight after compiling, or a Mac with too little room would do nothing else.
        if shutil.disk_usage(".").free < 10 * 2**30 and not just_compiled:
            shutil.rmtree("engine/target", ignore_errors=True)
            compiled = False
        just_compiled = False
        b, part = builds[found[0]], f"{found[1] + 1}/{PIECES}"
        name = f"#{b['number']}" if b["number"] else "main"
        # 7 of 14 first pieces took 611 to 759 seconds, and none of the 16 after them over 507 (2 January 2027, #6323). The last piece
        # compiles less than the others, and took 530 and 547 seconds as a Mac's first.
        if not compiled and found[1] + 1 < PIECES:
            print(f"::group::{name}, {b['commit']}, compiling before this Mac takes a piece", flush=True)
            make_ready(b["commit"])
            # When it doesn't compile, the piece says so.
            compiled = test(b["commit"], command, log, f"0/{PIECES}") is not None
            awake = just_compiled = True
            print("::endgroup::", flush=True)
            continue
        job = insist(this_job)
        check = insist(post, b["commit"], MAC, "in_progress", title=f"Piece {part} is on a Mac now", job=job, piece=f":{part}")
        print(f"::group::{name}, {b['commit']}, piece {part}", flush=True)
        make_ready(b["commit"])
        passed = test(b["commit"], command, log, part)
        awake = True
        print(f"::endgroup::\n{name}, {b['commit'][:9]}, piece {part}: {'left the queue' if passed is None else 'passed' if passed else 'failed'}", flush=True)
        if passed is None:
            insist(post, b["commit"], MAC, "completed", "cancelled", f"Piece {part}: the build left the queue", check=check)
        elif passed:
            insist(post, b["commit"], MAC, "completed", "success", f"Piece {part} passed", check=check, job=job, piece=f":{part}")
        else:
            # Neutral, because it can be another build's fault, or chance. `reconcile` names the one that's to blame.
            with open(log, errors="replace") as said:
                what = "\n".join(f"- `{t}`" for t in failed_tests(said.read()))
            insist(post, b["commit"], MAC, "completed", "neutral", f"Piece {part} failed, cause not known yet", what, check=check, job=job, piece=f":{part}")


def minutes_here(run):
    """How long this run has had its Mac."""
    began = [j["started_at"] for j in api(f"{REPO()}/actions/runs/{run['id']}/jobs")["jobs"] if j["status"] == "in_progress"]
    return (time.time() - calendar.timegm(time.strptime(began[0], "%Y-%m-%dT%H:%M:%SZ"))) / 60 if began else 0


def ask(builds, commit):
    """How many Macs to ask for, and how many are in line already. A build asks only for the pieces it needs itself, because all of them
    ask at the same moment when the queue starts again. The first one, and the look every 15 minutes (`commit` is None), also keep one
    build's worth here or on their way. A Mac with under an hour and a half left doesn't count for that: the next takes an hour."""
    here, in_line = macs("in_progress"), len(macs("queued")) + len(macs("pending"))
    idle = max(len(here) - sum(p["going"] for b in builds for p in b["pieces"]), 0)
    needed = picks(builds, IN_LINE)
    without = needed[idle + in_line:]  # the Macs that are here or on their way take the first
    more = sum(commit in (None, builds[place]["commit"]) for place, _ in without)
    if len(builds) > 1 and commit in (None, builds[1]["commit"]):
        more = max(more, more + PIECES - len(without) - in_line - sum(minutes_here(r) < STAYS - 90 for r in here))
    return max(min(more, IN_LINE - in_line), 0), in_line


def give_way(main):
    """The releases that should stop waiting for a Mac. Each was asked for before the way to release changed, so it can't build main's
    newest commit, and since the last release a Mac failed on what that older way still builds. The rest of them would fail too, one
    Mac after another, ahead of the release that may have the fix (#5152). Until their way fails they stay: what they build is worth a
    Mac. They stay too until one that can build the newest waits for a Mac itself."""
    path = f"{REPO()}/actions/workflows/{RELEASES}/runs?event=push&branch=main"
    waiting = api(f"{path}&status=queued&per_page=100")["workflow_runs"]
    if not waiting:
        return []
    fetch(*{r["head_sha"] for r in waiting})
    way = lambda r: run("git", "ls-tree", r["head_sha"], "--", *ITS_WAY)
    now = run("git", "ls-tree", main, "--", *ITS_WAY)
    able = [r for r in waiting if way(r) == now]
    older = [r for r in waiting if r not in able and any(r["id"] < a["id"] for a in able)]
    if not older:
        return []
    out = max((r["published_at"] for r in api(f"{REPO()}/releases?per_page=30") if r["tag_name"].startswith("v2-") and r["published_at"]), default="")
    failures = [r for r in api(f"{path}&status=failure&per_page=10")["workflow_runs"] if r["updated_at"] > out]
    failures = [r for r in failures if any(j["conclusion"] == "failure" and j["completed_at"] > out for j in release_macs(r))]
    if not failures or not any(waits_for_a_mac(r) for r in able):
        return []
    fetch(*{r["head_sha"] for r in failures})
    failed = {way(r) for r in failures}
    return [r for r in older if way(r) in failed]


def end_releases(main):
    """It comes after the asking and never fails it."""
    try:
        for r in give_way(main):
            if waits_for_a_mac(r):  # its Mac may have come since
                run("gh", "api", "-X", "POST", f"{REPO()}/actions/runs/{r['id']}/cancel")
                print(f"Release run {r['id']} ({r['head_sha'][:9]}) gave up its place for a Mac: it can't build the newest commit, and what it can build failed.")
    except (subprocess.SubprocessError, ValueError, KeyError) as error:  # another build may have just done it
        print(f"couldn't look for releases to end: {getattr(error, 'stderr', '') or error}", file=sys.stderr)


def release_macs(r):
    return [j for j in api(f"{REPO()}/actions/runs/{r['id']}/jobs?per_page=100")["jobs"] if j["name"] == MAC_RELEASE]


def waits_for_a_mac(r):
    """It asks for its Mac once the other systems' builds are on their way, and says so in a job of its own."""
    return any(j["status"] == "queued" for j in release_macs(r))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["work", "settle", "ask"])
    parser.add_argument("--commit")
    parser.add_argument("--minutes", type=int, default=STAYS)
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
        more, in_line = ask(builds, args.commit)
        print(f"{in_line} in line for a Mac, {more} more asked for.")
        for _ in range(more):
            try:
                run("gh", "workflow", "run", "rust-v2-macos.yml", "--repo", os.environ["GITHUB_REPOSITORY"], "--ref", os.environ["ASK_FROM"])
            except subprocess.SubprocessError as error:
                print(f"couldn't ask for one: {getattr(error, 'stderr', '') or error}", file=sys.stderr)
        if not TRIAL:
            end_releases(builds[0]["commit"])


if __name__ == "__main__":
    main()
