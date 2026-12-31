"""Kills a released daemon in the middle of its bundle sync's merge, lets newer files arrive, and starts it again.
Usage: sync.py <folder with the release> <folder with the older release> <case>...
In `upgrade` the older release is the one killed, and the release is started on what it left."""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from base import BIN, Agent, log, result, until

OLD = pathlib.Path(sys.argv[2]).resolve()
GIT = shutil.which("git")
WRAPPER = f"""#!/bin/bash
ff= at=
prev=
for a in "$@"; do
  [ "$a" = --ff-only ] && ff=1
  [ "$prev" = -C ] && [ -z "$at" ] && at=$a
  prev=$a
done
if [ -n "$ff" ] && [ -f "$HOME/kill" ]; then
  how=$(cat "$HOME/kill"); rm "$HOME/kill"
  if [ "$how" = partway ]; then
    "{GIT}" -C "$at" show origin/main:a.md > "$at/a.md"
  fi
  cp "$at/state/bundle-sync-interrupted" "$HOME/marker" 2>/dev/null
  kill -9 $PPID
  echo "$how" > "$HOME/killed"
  exit 1
fi
exec "{GIT}" "$@"
"""


class World:
    def __init__(self):
        self.agent = a = Agent(senses=False, bundle={
            ".gitignore": "state/\n", "a.md": "base\n", "b.md": "base\n", "arc/x.json": '{"n": 0}\n'})
        settings = json.loads((a.root / "agent.json").read_text())
        settings["sync"] = {"enabled": True, "remote": "origin", "branch": "main"}
        a.write("agent.json", json.dumps(settings, indent=1))
        shim = a.home / "shim"
        shim.mkdir()
        (shim / "git").write_text(WRAPPER)
        (shim / "git").chmod(0o755)
        a.env["PATH"] = f"{shim}:{a.env['PATH']}"
        self.sh("git config --global user.name w; git config --global user.email w@example.com; "
                "git config --global init.defaultBranch main; git init -q --bare remote.git")
        self.sh(f"cd '{a.root}' && git init -q && git add -A && git commit -qm base "
                "&& git remote add origin ../../remote.git && git push -q -u origin main && cd ../.. "
                "&& git clone -q remote.git other && cd other && echo remote > a.md && echo remote > b.md "
                "&& echo remote > c.md && git add -A && git commit -qm remote && git push -q")

    def sh(self, script):
        done = subprocess.run(["bash", "-c", script], cwd=self.agent.home, capture_output=True, text=True,
                              env={**self.agent.env, "PATH": os.environ["PATH"]})
        if done.returncode:
            log("sh failed:", script[:200], done.stdout, done.stderr)
        return done.stdout.strip()

    def start(self, folder=BIN):
        a = self.agent
        out = open(a.home / "daemon.log", "ab")
        a.daemon = subprocess.Popen(
            [folder / "ouro-v2", "up", "--foreground", "--bundle", a.root, "--credential-file", a.cred],
            env=a.env, stdout=out, stderr=out, cwd=a.home)

    def passes(self, since):
        """The next pass's report, once it is written."""
        file = self.agent.root / "state/bundle-sync.json"

        def read():
            try:
                got = json.loads(file.read_text())
            except (OSError, ValueError):
                return None
            return got if got.get("at_ms", 0) > since else None
        return until("a sync pass", read, 120)

    def seen(self):
        shown = self.sh("for f in a.md b.md c.md card.md card2.md arc/x.json; do "
                        "echo \"$f=$(git -C remote.git show main:$f 2>/dev/null)\"; done")
        return dict(line.split("=", 1) for line in shown.splitlines())


def case(name):
    w = World()
    a = w.agent
    if name != "plain":
        (a.home / "kill").write_text("early" if name == "upgrade" else name)
        w.start(OLD if name == "upgrade" else BIN)
        gone = until("the kill", lambda: (a.home / "killed").exists() and a.daemon.poll() is not None, 120)
        marker = (a.home / "marker").read_text().strip() if (a.home / "marker").exists() else None
        log("killed:", bool(gone), "exit", a.daemon.poll(), "marker", marker)
        log("status then:", w.sh(f"git -C '{a.root}' status --porcelain").replace("\n", " | "))
        if name == "partway":
            w.sh(f"cd '{a.root}' && echo card > card.md && git add card.md && git commit -qm card card.md"
                 " && echo card2 > card2.md && git add card2.md && git commit -qm card2 card2.md")
        a.write("arc/x.json", '{"n": 1}\n')
    reports = []
    for turn in range(3 if name != "plain" else 1):
        since = int(time.time() * 1000)
        w.start()
        got = w.passes(since) or {"problem": "no pass was reported"}
        reports.append(got.get("problem"))
        log("pass", turn + 1, json.dumps(got))
        a.write("arc/x.json", json.dumps({"n": turn + 2}) + "\n")
        a.stop()
    doctor = [line for line in a.ouro("doctor").splitlines() if "git remote" in line]
    seen = w.seen()
    left = (a.root / "state/bundle-sync-interrupted").exists()
    both = seen["a.md"] == seen["b.md"] == seen["c.md"] == "remote" and '"n"' in seen["arc/x.json"]
    cards = name != "partway" or (seen["card.md"], seen["card2.md"]) == ("card", "card2")
    daemons = name == "plain" or seen["arc/x.json"] != '{"n": 0}'
    level = w.sh(f"git -C '{a.root}' fetch -q; git -C '{a.root}' rev-list --count HEAD...origin/main") == "0"
    here = w.sh(f"cd '{a.root}' && cat a.md b.md c.md").split() == ["remote"] * 3
    result(4525, name, works=both and cards and daemons and level and here and not reports[-1] and not left,
           problems=reports, on_the_remote=seen, marker_left=left, level=level, doctor=doctor)
    if reports[-1]:
        a.tail(15)


for name in sys.argv[3:]:
    log("=====", name)
    case(name)
