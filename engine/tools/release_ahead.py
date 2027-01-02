#!/usr/bin/env python3
"""A release that's ready before its change lands (rust-v2-release.yml, rust-v2-release-macos.yml).

The merge queue tests the very commit that will be on main, so that commit's release is built beside its tests, and passes
the same checks. When it lands, main's own workflow finds those programs by their commit, says in them that it's on main,
signs them and publishes them. Nothing that isn't merged meets a secret. With no such build, the release is built after the
merge, as it always was.

  release_ahead.py changed --base <c>    whether HEAD changes what a release is made of
  release_ahead.py find --to <folder>    fetches the build ahead of what just landed, or says why there is none
  release_ahead.py stamp --commit <c> --main <c> --version <v> <folder>   says in each program that its commit is on main
  release_ahead.py round --to <folder>   on a Mac: builds the queued commit most likely to land, once
  release_ahead.py ask                   asks for Macs to do that, when none is
  release_ahead.py first --run <this run>   whether these Macs are needed, or a run asked for earlier has it

A build counts by where it was made, which GitHub says and a build can't: in the merge queue's own run on that commit, or on
a Mac that main's workflow runs.
"""

import argparse
import calendar
import os
import re
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor

import queue_macos as queue
import release_mac as numbers

RELEASE, MACS = "rust-v2-release.yml", "rust-v2-release-macos.yml"
MAC_TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin")
OTHER_TARGETS = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-pc-windows-msvc")
# What starts a release when it changes: `on.push.paths` in rust-v2-release.yml. A test compares the two.
MADE_OF = (
    "engine/Cargo.toml", "engine/Cargo.lock", "engine/rust-toolchain.toml", "engine/build-commit.rs", "engine/crates", "engine/senses", "engine/words",
    "engine/.cargo", ".cargo", "engine/Dockerfile.v2", "engine/.dockerignore", "engine/tools/package-release.py", "engine/tools/test_release_binaries.py", "engine/tools/release_mac.py",
    "engine/tools/release_ahead.py", "engine/tools/release_ahead_macos.sh", "engine/tools/release_changes.py", "engine/tools/Register-OuroStartup.ps1", "engine/tools/lived-in",
    ".github/workflows/rust-v2-release.yml", ".github/workflows/rust-v2-release-macos.yml",
)
# How far back it looks for a commit that landed and isn't released, as release_mac.py does for pushes.
RECENT = numbers.RECENT
# How a Mac builds and checks a release. A Mac keeps the copies it began with, so what it makes counts only for a commit that has
# the same ones: a check that a commit adds is a check its own release has to pass.
HOW = ("engine/tools/release_ahead.py", "engine/tools/release_ahead_macos.sh", "engine/tools/package-release.py", f".github/workflows/{MACS}")
LOOK = 30  # seconds between looks at a build that's still going
# Minutes a landed commit waits for its build ahead to end. One took 13 to 20 on 31 December 2026 (Slugger). A build that takes
# longer is stuck, and the release is built after the merge, which only then asks for its Mac.
PATIENCE = 20
# Minutes after which a run's Macs don't count as there any more: they stop after 6 hours, and the next ones take most of an hour
# to come. Slugger, 31 December 2026, a guess.
STAYS = 240
UPLOAD = 180  # seconds a Mac may take to hand over what it has just built
# What the build script leaves room for, by `room` in engine/build-commit.rs.
RECORD = rb"\x1eouro-v2-build:(?:NAME:)?(COMMIT)\|\|\|false\|(VERSION)\|\|([0-9a-f,]*)\|,{84}\x1e"


def git(*command):
    return numbers.run("git", *command)


def api(path):
    return queue.api(f"{queue.REPO()}/{path}")


def made_of(commit):
    """Everything in this commit that a release is made of. A lookup that fails stops here and never reads as \"nothing\"."""
    return git("ls-tree", commit, "--", *MADE_OF)


# One Mac builds both kinds, so one is enough for a release, and two build two commits. With a Mac for each kind, a commit needed
# both to come, and the slower one missed most landings (1 January 2027). Compiling both took 13 minutes there, one kind 9.
ON_MACS = "apple-darwin"


def check_name():
    return f"release build ({ON_MACS})" + (" (trial)" if queue.TRIAL else "")


# --- After the merge -------------------------------------------------------------------------------------------------------


def from_the_queue(commit):
    """The queue's own run that built this commit for Linux and Windows: (its id, whether it passed), or None. Its workflow is
    the commit's own, which is what landed."""
    runs = api(f"actions/workflows/{RELEASE}/runs?head_sha={commit}&event=merge_group&per_page=20")["workflow_runs"]
    for run in runs:
        if run["head_sha"] == commit and run["event"] == "merge_group" and run["conclusion"] == "success":
            return run["id"], True
    return next(((run["id"], False) for run in runs if run["status"] != "completed"), None)


def same_way(one, other):
    return git("ls-tree", one, "--", *HOW) == git("ls-tree", other, "--", *HOW)


def from_a_mac(commit):
    """The run of main's workflow whose Mac built this commit, as above."""
    for artifact in api(f"actions/artifacts?name=ahead-{ON_MACS}-{commit}&per_page=20")["artifacts"]:
        run = api(f"actions/runs/{artifact['workflow_run']['id']}")
        if (not artifact["expired"] and run["path"].split("@")[0] == f".github/workflows/{MACS}" and run["event"] == "workflow_dispatch"
                and run["head_branch"] == "main" and run["head_repository"]["id"] == run["repository"]["id"] and on_main(run["head_sha"]) and same_way(run["head_sha"], commit)):
            return run["id"], True
        print(f"Not taking {artifact['name']} from run {run['id']}: it wasn't made by main's {MACS} as this commit has it.", file=sys.stderr)
    lately = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - UPLOAD))
    for check in checks(commit):
        going = check["conclusion"] is None or check["conclusion"] == "success" and check["completed_at"] > lately
        if going and alive(check):
            return check["external_id"], False
    return None


def checks(commit):
    return api(f"commits/{commit}/check-runs?check_name={check_name().replace(' ', '%20')}&filter=all")["check_runs"]


def begun_before(commit, mine):
    """Whether another Mac that's still at it began this commit first. Two that look in the same seconds both find it free."""
    try:
        return any(check["id"] < mine and check["conclusion"] is None and alive(check) for check in checks(commit))
    except Exception as error:  # building it twice is better than a check that looks as if it still goes
        print(f"couldn't see whether another Mac has it: {error}", file=sys.stderr)
        return False


def alive(check):
    """Whether the job that wrote this check is still on its Mac. `round_` puts it in `external_id`, because GitHub puts a page of
    its own in `details_url`, whatever we send."""
    job = check["external_id"].partition(":")[2]
    return bool(job) and api(f"actions/jobs/{job}")["status"] != "completed"


def on_main(commit):
    return subprocess.run(["git", "merge-base", "--is-ancestor", commit, "refs/remotes/origin/main"], capture_output=True).returncode == 0


def built(commit, end):
    """{what to fetch: the run that has it} when everything is built, or None. It waits for what's still going, because that was
    asked for before anything asked now."""
    ask_for = {"the queue": lambda: from_the_queue(commit), "a Mac": lambda: from_a_mac(commit)}
    done = {}
    while True:
        for part in [p for p in ask_for if p not in done]:
            run = ask_for[part]()
            if not run:
                print(f"{commit[:9]} has no build ahead: {part} didn't build it.", file=sys.stderr)
                return None
            if run[1]:
                done[part] = run[0]
        going = [part for part in ask_for if part not in done]
        if not going:
            return {target: done["the queue"] for target in OTHER_TARGETS} | {ON_MACS: done["a Mac"]}
        if time.monotonic() > end:
            print(f"{commit[:9]}: {', '.join(going)} took too long.", file=sys.stderr)
            return None
        print(f"Waiting for {commit[:9]}: {', '.join(going)}.", file=sys.stderr)
        time.sleep(LOOK)


def fetch(run, artifact, folder):
    numbers.run("gh", "run", "download", str(run), "--repo", os.environ["GITHUB_REPOSITORY"], "--name", artifact, "--dir", folder)


def find(head, folder):
    """(what landed and is fetched, whether nothing is left to build). The first is None when nothing was built ahead.

    Only commits with the very programs of `head` count. Those ahead of them had a push of their own, or never passed the queue's
    tests by themselves: when a change and its fix land together, only the last of them has passed."""
    git("fetch", "--quiet", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main")
    head = git("rev-parse", head)
    if not on_main(head):
        raise SystemExit(f"::error::{head} isn't on main.")
    end = time.monotonic() + PATIENCE * 60
    whole = made_of(head)
    for commit in git("rev-list", "--first-parent", f"--max-count={RECENT}", head).split():
        if made_of(commit) != whole:
            break
        if tag := numbers.released(commit):
            print(f"{commit[:9]} is in {tag} already.", file=sys.stderr)
            return None, True
        if runs := built(commit, end):
            with ThreadPoolExecutor() as together:
                # What a Mac hands over has a folder for each kind in it already.
                list(together.map(lambda t: fetch(runs[t], f"ahead-{t}-{commit}", folder if t == ON_MACS else os.path.join(folder, t)), runs))
            return commit, True
    return None, False


def stamp(program, name, commit, main, version):
    """Says in one program that its commit is on main. It fails unless the program is a clean build of exactly this commit."""
    with open(program, "rb") as file:
        data = file.read()
    # ouro-v2's record has no name in it: `sense_version_asked` and `run_printing` write them.
    pattern = RECORD.replace(b"(?:NAME:)?", b"" if name == "ouro-v2" else re.escape(name).encode() + b":")
    pattern = pattern.replace(b"COMMIT", commit.encode()).replace(b"VERSION", re.escape(version).encode())
    records = list(re.finditer(pattern, data))
    if len(records) != 1:
        raise SystemExit(f"::error::{program} has {len(records)} records of a clean build of {commit} as {version}, not one.")
    old = records[0]
    start = data[old.start():old.start(1)]
    new = start + b"|".join([commit.encode(), main.encode(), b"true", b"false", version.encode(), commit.encode(), old[3], b""]) + b"\x1e"
    if len(new) != len(old[0]):
        raise SystemExit(f"::error::{program}: the record would change its length.")
    data = data[:old.start()] + new + data[old.end():]
    if f"|||false|{version}||".encode() in data:
        raise SystemExit(f"::error::{program} says somewhere else too that it isn't known to be on main.")
    with open(program, "wb") as file:
        file.write(data)


def stamp_all(folder, commit, main, version):
    if not on_main(commit) or not on_main(main):
        raise SystemExit(f"::error::{commit} isn't on main, so nothing may say it is.")
    with open("engine/crates/ouro-core/release-binaries.txt") as file:
        names = file.read().split()
    if sorted(os.listdir(folder)) != sorted((*OTHER_TARGETS, *MAC_TARGETS)):
        raise SystemExit(f"::error::{sorted(os.listdir(folder))} isn't one folder for each target.")
    for target in (*OTHER_TARGETS, *MAC_TARGETS):
        end = ".exe" if "windows" in target else ""
        there = sorted(os.listdir(os.path.join(folder, target)))
        if there != sorted(name + end for name in names):
            raise SystemExit(f"::error::{target} has {there}, not the programs in release-binaries.txt.")
        for name in names:
            stamp(os.path.join(folder, target, name + end), name, commit, main, version)


# --- Beside the queue's tests ----------------------------------------------------------------------------------------------


def order(builds):
    """The places of the builds worth making, most likely to land first. builds, main first and then the queue from its front:
    `new` (it changes what a release is made of), `tested` (a Mac tests it now, or has passed it) and `out` (it can't land).

    What lands is what the test Macs pass, so their build goes first. When it lands, its release is the one of the last build at
    or ahead of it that is `new`."""
    def stands_for(place):
        return next((i for i in range(place, 0, -1) if builds[i]["new"] and not builds[i]["out"]), None)
    near = range(min(queue.LANDS, len(builds) - 1), 0, -1)
    tries = [stands_for(i) for i in near if builds[i]["tested"]] + [stands_for(i) for i in near[:1]]
    tries += [i for i in range(1, len(builds)) if builds[i]["new"] and not builds[i]["out"]]
    return list(dict.fromkeys(i for i in tries if i))


def read():
    builds = queue.commits()
    queue.fetch("+refs/heads/main:refs/remotes/origin/main", *(b["commit"] for b in builds))
    seen = set()
    for b in builds:
        what = made_of(b["commit"])
        b["new"] = bool(b["number"]) and what not in seen
        seen.add(what)
        b["tested"] = any(c["conclusion"] in queue.PASS or c["status"] != "COMPLETED" for c in b["mac"])
        b["out"] = b.get("state") == "UNMERGEABLE"
    return builds


def sudo(*command, check=True):
    return subprocess.run(["sudo", "-n", *command], check=check, capture_output=not check)


# main's compiled libraries. Not in the checkout, where a commit with files of its own at that place would change them.
CACHE = lambda: os.path.join(os.environ["RUNNER_TEMP"], "main-target")
# Where their source is while anything is compiled, here and when main compiles them. Cargo knows a compiled library by that folder.
# With a folder in each new user's home, every build ahead compiled them all again (2 January 2027, #6473).
LIBRARIES = "/opt/ouro-cargo"
SOURCES = lambda: os.path.join(os.environ["RUNNER_TEMP"], "main-cargo")


def make_room(commit, user, number):
    """A new user, whose home has this commit, main's caches and nothing another commit left. Everything that isn't merged runs as
    such a user. Without that, code that never lands could change the programs of the next commit, and those are signed.

    It has no password, so nobody can become it, and it's in no group with anybody. A copy on a Mac's disk shares what it was
    copied from until one of them changes, so this takes seconds."""
    home = f"/Users/{user}"
    git("checkout", "--quiet", "--force", "--detach", commit)
    for key, value in {"UserShell": "/bin/bash", "UniqueID": str(number), "PrimaryGroupID": str(number), "NFSHomeDirectory": home}.items():
        sudo("dscl", ".", "-create", f"/Users/{user}", key, value)
    sudo("mkdir", "-p", f"{home}/tmp")
    sudo("rm", "-rf", LIBRARIES)
    for there, here in (os.path.expanduser("~/.rustup"), f"{home}/.rustup"), (SOURCES(), LIBRARIES):
        os.makedirs(there, exist_ok=True)  # GitHub may have thrown main's cache away
        sudo("cp", "-cRp", there, here)
    sudo("cp", "-cRp", os.getcwd(), f"{home}/ouroboros")
    sudo("rm", "-rf", f"{home}/ouroboros/engine/target")
    sudo("cp", "-cRp", CACHE(), f"{home}/ouroboros/engine/target")
    sudo("cp", os.path.join(os.path.dirname(os.path.abspath(__file__)), "release_ahead_macos.sh"), f"{home}/build.sh")
    sudo("chown", "-R", f"{user}:{number}", home, LIBRARIES)
    return home


def end_all(user, number):
    """Stops everything this user runs, and what would start it again."""
    for _ in range(2):  # what it runs could put back what would start it
        while sudo("pkill", "-9", "-u", user, check=False).returncode == 0:
            time.sleep(0.2)
        sudo("crontab", "-r", "-u", user, check=False)
        sudo("launchctl", "bootout", f"user/{number}", check=False)
    sudo("find", "/private/tmp", "/private/var/tmp", "/Users/Shared", "-user", user, "-delete", check=False)


def wanted(commit):
    """Whether this commit can still be released: it's queued, or it landed."""
    try:
        queue.fetch("+refs/heads/main:refs/remotes/origin/main")
        return on_main(commit) or commit in [b["commit"] for b in queue.commits(just_places=True)]
    except Exception as error:  # GitHub not answering says nothing about the build
        print(f"couldn't look at the queue: {error}", file=sys.stderr)
        return True


# What release_ahead_macos.sh ends with, and what that says. Each has words of its own so that they can be counted (#6222). None is
# proof against the change: a full disk fails cargo too, and many of the gate's waits have a limit that a slow Mac can pass.
GATE, COMPILE = 3, 4
BUILT, SAYS = "Built", {GATE: "The release gate failed", COMPILE: "cargo build failed"}


def plain(folder):
    """Whether it has a folder for each kind and only files in those. A link could name what only this job can read."""
    with os.scandir(folder) as kinds:
        kinds = list(kinds)
    if sorted(k.name for k in kinds) != sorted(MAC_TARGETS) or not all(k.is_dir(follow_symlinks=False) for k in kinds):
        return False
    return all(os.path.isfile(p) and not os.path.islink(p) for p in (os.path.join(k.path, name) for k in kinds for name in os.listdir(k.path)))


def build(commit, version, folder, nth):
    """(How it ended, more on that). BUILT when it passed, with the programs in the folder. None when nobody wants it any more."""
    user, number = f"builder{nth}", 7000 + nth
    home = make_room(commit, user, number)
    # A new environment, so nothing of this job's goes along: no token, and none of the files that steer its next steps.
    path = "/opt/homebrew/opt/rustup/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    going = subprocess.Popen(["sudo", "-n", "-u", user, "env", "-i", f"HOME={home}", f"CARGO_HOME={LIBRARIES}", f"USER={user}", f"PATH={path}", f"TMPDIR={home}/tmp/", "LANG=en_US.UTF-8", f"OURO_V2_VERSION={version}",
                              "bash", "-c", 'cd "$HOME/ouroboros" && exec bash "$HOME/build.sh" "$HOME/built"'], stdin=subprocess.DEVNULL, cwd="/")
    end = time.monotonic() + queue.LONGEST * 60
    try:
        while going.poll() is None:
            try:
                going.wait(queue.LOOK)
            except subprocess.TimeoutExpired:
                if time.monotonic() > end:
                    return f"It was still going after {queue.LONGEST} minutes", ""
                if not wanted(commit):
                    return None, ""
        end_all(user, number)
        if going.returncode:
            return SAYS.get(going.returncode, f"The Mac's script ended with {going.returncode}"), gate_said(user, home) if going.returncode == GATE else ""
        if os.path.islink(f"{home}/built"):
            return "What it built isn't plain programs", ""
        shutil.copytree(f"{home}/built", folder, symlinks=True)
        if not plain(folder):
            shutil.rmtree(folder)
            return "What it built isn't plain programs", ""
        return BUILT, ""
    finally:
        end_all(user, number)
        going.wait()
        sudo("rm", "-rf", home, LIBRARIES, check=False)


def gate_said(user, home):
    """The gate's scorecard. The commit's own code ran where it lies, so it's read as the user that wrote it, who can't read anything
    of this job's, and only when it's a plain file: another kind could keep this waiting for ever."""
    read = subprocess.run(["sudo", "-n", "-u", user, "sh", "-c", 'test -f "$1" && exec head -c 20000 "$1"', "sh", f"{home}/gate.md"], stdin=subprocess.DEVNULL, capture_output=True, cwd="/")
    return read.stdout.decode(errors="replace").replace("\0", "")


def round_(folder, idle, tried):
    """Builds one queued commit and leaves the programs in the folder. Answers the commit, or None when there was nothing to build
    for that many minutes."""
    shutil.rmtree(folder, ignore_errors=True)
    end, mine = time.monotonic() + idle * 60, os.environ["GITHUB_SHA"]
    while True:
        if time.time() > int(os.environ["LAST_START"]):
            print("This Mac's time is nearly up, so it leaves the next build to another.")
            return None
        builds = read()
        if not same_way(mine, builds[0]["commit"]):
            print("main builds releases ahead in another way than this Mac does, so it leaves that to the next one.")
            return None
        commit = next((b["commit"] for b in (builds[i] for i in order(builds)) if b["commit"] not in tried and same_way(mine, b["commit"]) and not from_a_mac(b["commit"])), None)
        if not commit:
            if time.monotonic() > end:
                print(f"No queued build needed a release for {idle} minutes.")
                return None
            time.sleep(2 * queue.LOOK)
            continue
        tried.add(commit)
        version, job = numbers.version(commit), queue.this_job()
        check = queue.post(commit, check_name(), "in_progress", title="On a Mac now", job=job, piece=f":{job}")
        if begun_before(commit, check):
            queue.post(commit, check_name(), "completed", "cancelled", "Another Mac began it first", job=job, check=check, piece=f":{job}")
            tried.discard(commit)  # should that Mac fail, this one may try
            continue
        # Neutral, because nothing waits for this. Without it the release is built after the merge.
        said, ended = ("neutral", "The Mac stopped, so this one is built after it lands"), None
        try:
            print(f"::group::{commit}, {version}", flush=True)
            ended, more = build(commit, version, folder, len(tried))
            said = ("cancelled", "The build left the queue") if ended is None else ("success", BUILT) if ended == BUILT else ("neutral", f"{ended}, so this one is built after it lands", more)
        except Exception as error:
            # This run goes on for hours, and its log can't be read before it ends.
            said = ("neutral", "The Mac couldn't start on it, so this one is built after it lands", f"{type(error).__name__}: {error}"[:2000])
            raise
        finally:
            print(f"::endgroup::\n{commit[:9]}: {said[1]}", flush=True)
            queue.post(commit, check_name(), "completed", *said, job=job, check=check, piece=f":{job}")
        if ended == BUILT:
            return commit
        end = time.monotonic() + idle * 60


def at_it(before=None):
    """The runs that build releases ahead, or wait for their Macs, asked for before this one."""
    runs = api(f"actions/workflows/{MACS}/runs?event=workflow_dispatch&branch=main&per_page=30")["workflow_runs"]
    young = time.time() - STAYS * 60
    there = [r for r in runs if r["status"] != "completed" and (not before or r["id"] < before) and calendar.timegm(time.strptime(r["run_started_at"], "%Y-%m-%dT%H:%M:%SZ")) > young]
    # One asked for before the way to build changed leaves as soon as its Mac comes: `round_`.
    queue.fetch("+refs/heads/main:refs/remotes/origin/main", *{r["head_sha"] for r in there})
    there = [r["id"] for r in there if same_way(r["head_sha"], "refs/remotes/origin/main")]
    # Each run has two Macs. One of them alone misses too many landings, so a run whose other Mac is through doesn't do.
    return [run for run in there if all(j["status"] != "completed" for j in numbers.jobs(run) if j["name"].startswith("releases ahead"))]


def ask():
    there = at_it()
    print(f"Runs that build releases ahead: {there or 'none, so one is asked for'}.")
    if not there:
        numbers.run("gh", "workflow", "run", MACS, "--repo", os.environ["GITHUB_REPOSITORY"], "--ref", "main")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("what", choices=["changed", "find", "stamp", "round", "ask", "first"])
    parser.add_argument("folder", nargs="?")
    for name in "base", "to", "commit", "main", "version":
        parser.add_argument(f"--{name}")
    parser.add_argument("--run", type=int)
    # Minutes a Mac waits for something to build. It took most of an hour to come. Slugger, 31 December 2026, a guess.
    parser.add_argument("--idle", type=int, default=45)
    args = parser.parse_args()
    if args.what == "changed":
        print(f"changed={'true' if made_of(args.base) != made_of('HEAD') else 'false'}")
    elif args.what == "find":
        commit, whole = find("HEAD", args.to)
        print(f"commit={commit or ''}\nversion={numbers.version(commit) if commit else ''}\nnothing-left={'true' if whole else 'false'}")
    elif args.what == "stamp":
        stamp_all(args.folder, args.commit, args.main, args.version)
    elif args.what == "round":
        said, kept = os.environ["GITHUB_ENV"], os.path.join(os.environ["RUNNER_TEMP"], "tried.txt")
        with open(said, "a") as file:
            file.write("BUILT=\n")  # the last one is handed over
        with open(kept, "a+") as file:
            file.seek(0)
            tried = set(file.read().split())
        try:
            commit = round_(args.to, args.idle, tried)
        finally:
            with open(kept, "w") as file:
                file.write("\n".join(sorted(tried)))
        with open(said, "a") as file:
            file.write(f"BUILT={commit}\n" if commit else "OVER=true\n")
    elif args.what == "first":
        # Many queue builds start in the same moment and all see none, so each asks. The run asked for first goes on.
        there = at_it(before=args.run)
        print(f"needed={'false' if there else 'true'}")
    else:
        ask()


if __name__ == "__main__":
    main()
