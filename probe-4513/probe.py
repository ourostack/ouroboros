"""Compare what two releases of the peer watch say of the same throwaway agents (#4513)."""
import json
import os
import plistlib
import signal
import subprocess
import sys
import time
from pathlib import Path

MODE = sys.argv[1]  # "waiting": the real update job waits meanwhile. "plain": it doesn't run.
HOME = Path.home()
BIN = HOME / ".local/bin"
AGENTS = HOME / "Library/LaunchAgents"
UID = os.getuid()
OLD, NEW = "v2-2.0.73", "v2-2.0.329"
JOB = "bot.ouro.v2.auto-update"
SLOW_START, NEVER = 270, 100000
LIMIT = 36 * 60 if MODE == "waiting" else 24 * 60


def sh(*args, check=True):
    done = subprocess.run([str(a) for a in args], text=True, capture_output=True)
    if check and done.returncode:
        raise SystemExit(f"{args} failed: {done.stdout}{done.stderr}")
    return done.stdout


def wait_for(what, read, limit=120):
    end = time.monotonic() + limit
    while time.monotonic() < end:
        found = read()
        if found:
            return found
        time.sleep(0.5)
    raise SystemExit(f"timed out waiting for {what}")


def write_bundle(root, name):
    (root / "psyche").mkdir(parents=True)
    (root / "psyche/SOUL.md").write_text("I answer.")
    lane = {"provider": "synthetic", "model": "synthetic-1"}
    (root / "agent.json").write_text(json.dumps({
        "name": name, "desk": False, "outward": lane, "inner": lane, "autoUpdate": MODE == "waiting",
        "senses": {"cli": {"enabled": True}, "a2a": {"enabled": True}}}))


def load(label, args, log):
    path = AGENTS / f"{label}.plist"
    path.write_bytes(plistlib.dumps({
        "Label": label, "ProgramArguments": [str(a) for a in args], "KeepAlive": True, "RunAtLoad": True,
        "ProcessType": "Interactive", "StandardOutPath": str(log), "StandardErrorPath": str(log)}))
    sh("launchctl", "bootstrap", f"gui/{UID}", path)


class Peer:
    def __init__(self, name, port):
        self.name, self.url = name, f"http://127.0.0.1:{port}/"
        self.root = HOME / f"AgentBundles/{name}.ouro"
        write_bundle(self.root, name)
        self.slow = HOME / f"slow-{name}"
        # Starts the release itself, after a pause when this check asks for a slow or dead start.
        program = BIN / f"ouro-v2-{name}"
        program.write_text(f'#!/bin/sh\nif [ "$1" = up ] && [ -f {self.slow} ]; then sleep "$(cat {self.slow})"; fi\n'
                           f'exec {BIN}/ouro-v2 "$@"\n')
        program.chmod(0o755)
        key = ["--identity-id", name, "--plaintext-key-dir", HOME / f"keys-{name}"]
        self.did = json.loads(sh(BIN / "sense-a2a", "identity", "--json", *key))["did"]
        load(f"bot.ouro.v2.{name}", [program, "up", "--synthetic", "--foreground", "--bundle", self.root],
             HOME / f"{name}.log")
        token = self.root / "state/sense-tokens/a2a.token"
        wait_for(f"{name}'s daemon", lambda: token.exists() and (self.root / "state/daemon.json").exists())
        peers = HOME / f"peers-{name}.json"
        peers.write_text('{"peers": []}')
        load(f"bot.ouro.v2.{name}.a2a",
             [BIN / "sense-a2a", "--agent-name", name, *key, "--listen", f"127.0.0.1:{port}",
              "--sense-socket", self.root / "state/sense.sock", "--token-file", token,
              "--seen-dir", HOME / f"seen-{name}", "--peers-file", peers, "--public-url", self.url],
             HOME / f"{name}-a2a.log")
        wait_for(f"{name}'s card", self.answers)

    def answers(self):
        out = sh("curl", "-s", "-m", "3", self.url + ".well-known/agent-card.json", check=False)
        try:
            card = json.loads(out)
        except ValueError:
            return False
        return card["did"] == self.did and card["metadata"]["ouro"].get("daemonAnswers") is not False

    def pid(self):
        out = sh("launchctl", "print", f"gui/{UID}/bot.ouro.v2.{self.name}")
        return int(next(l.split("=")[1] for l in out.splitlines() if l.strip().startswith("pid =")))

    def crash(self):
        """Its daemon dies, and what launchd starts instead never comes up."""
        self.slow.write_text(str(NEVER))
        os.kill(self.pid(), signal.SIGKILL)

    def restart(self, seconds):
        """A real `ouro-v2 restart`, whose new daemon takes this long to start."""
        self.slow.write_text(str(seconds))
        print(sh(BIN / "ouro-v2", "restart", "--bundle", self.root, check=False).strip(), flush=True)


class Watcher:
    def __init__(self, tag, peers):
        self.tag, self.root = tag, HOME / f"watch-{tag}/watcher.ouro"
        write_bundle(self.root, "watcher")
        listed = self.root / "state/senses/a2a/peers.json"
        listed.parent.mkdir(parents=True)
        listed.write_text(json.dumps({"peers": [{"did": p.did, "url": p.url, "name": p.name} for p in peers]}))
        program = HOME / f"releases/{tag}/ouro-v2"
        print("watcher:", sh(program, "--version").strip(), flush=True)
        log = open(HOME / f"watcher-{tag}.log", "w")
        self.child = subprocess.Popen([program, "up", "--synthetic", "--foreground", "--bundle", self.root,
                                       "--sense-socket", f"/tmp/{tag}.sock"], stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL)

    def seen(self):
        path = self.root / "state/events/a2a-peers.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def lines(self):
        path = self.root / "state/events/events.log"
        return [l for l in path.read_text().splitlines() if "a2a " in l] if path.exists() else []


def processes(*words):
    return [l.strip() for l in sh("ps", "-axo", "args").splitlines() if all(w in l for w in words)]


BIN.mkdir(parents=True, exist_ok=True)
AGENTS.mkdir(parents=True, exist_ok=True)
for binary in ("ouro-v2", "sense-a2a"):
    sh("cp", HOME / f"releases/{NEW}" / binary, BIN)
names = ["healthy", "outage", "planned"] + (["hung"] if MODE == "plain" else [])
peers = {name: Peer(name, 18080 + i) for i, name in enumerate(names)}
watchers = [Watcher(tag, peers.values()) for tag in (OLD, NEW)]
wait_for("both watchers to see every peer", lambda: all(
    len([s for s in w.seen().values() if s.get("machine") and s.get("agent")]) == len(peers) for w in watchers), 300)
print("cards as seen:", json.dumps(watchers[1].seen()["healthy"])[:300], flush=True)
machine = watchers[1].seen()["healthy"]["machine"]
status = f"~/.local/bin/ouro-v2 status --bundle ~/AgentBundles/healthy.ouro --json"
there = json.loads(sh("ssh", "-o", "BatchMode=yes", machine, status))
assert there["data"]["daemon_running"] is True, there

if MODE == "waiting":
    print(sh(BIN / "ouro-v2", "update", "--at-lull", "--bundle", peers["healthy"].root, check=False).strip())
    wait_for("the update job", lambda: processes("ouro-v2 update --at-lull --bundle"))
print("update job:", processes("ouro-v2 update --at-lull"), flush=True)

start = time.monotonic()
peers["outage"].crash()
peers["planned"].restart(SLOW_START)
if MODE == "plain":
    peers["hung"].restart(NEVER)
said = {w.tag: [] for w in watchers}
noted, planned_back, job_missing, restart_seen = -60, None, 0, 0
while time.monotonic() - start < LIMIT:
    at = time.monotonic() - start
    for w in watchers:
        assert w.child.poll() is None, f"{w.tag} ended"
        for line in w.lines()[len(said[w.tag]):]:
            said[w.tag].append((round(at / 60, 1), line))
            print(f"{at / 60:5.1f} min  {w.tag:10}  {line}", flush=True)
    if planned_back is None and at > 30 and peers["planned"].answers():
        planned_back = round(at / 60, 1)
        print(f"{at / 60:5.1f} min  planned answers again", flush=True)
    if at - noted >= 60:
        noted = at
        restarts = [l for l in processes(" restart --bundle ", "--replacing")]
        jobs = processes("ouro-v2 update --at-lull")
        job_missing += MODE == "waiting" and not jobs
        restart_seen += any("planned.ouro" in l for l in restarts)
        print(f"{at / 60:5.1f} min  restarts running {len(restarts)}, update jobs {len(jobs)}", flush=True)
    time.sleep(3)

print("\n== result ==")
print("mode:", MODE, "| planned answered again at", planned_back, "min | restart of planned seen at",
      restart_seen, "looks | looks without the update job:", job_missing)
for tag, lines in said.items():
    for name in names:
        print(f"{tag:10} {name:8}", [l for l in lines if f"a2a {name} " in l[1]] or "said nothing")
