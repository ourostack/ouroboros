"""Freezes two launchd daemons, one on the release before the fix and one on the release with it."""
import datetime, json, os, plistlib, signal, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path

HOME = Path.home()
AGENTS = HOME / "Library/LaunchAgents"
DOMAIN = f"gui/{os.getuid()}"


def say(*words):
    print(datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%SZ"), *words, flush=True)


class Agent:
    def __init__(self, name, exe):
        self.name, self.exe = name, exe
        self.root = HOME / "AgentBundles" / f"{name}.ouro"
        self.label = f"bot.ouro.v2.{name}"
        (self.root / "psyche").mkdir(parents=True)
        lane = {"provider": "stand-in", "model": "m1"}
        (self.root / "agent.json").write_text(json.dumps(
            {"name": name, "humanFacing": lane, "agentFacing": lane, "autoUpdate": False, "senses": {"cli": {"enabled": True}}}))
        (self.root / "psyche/SOUL.md").write_text("I keep promises.")
        self.plist = AGENTS / f"{self.label}.plist"
        self.plist.write_bytes(plistlib.dumps({
            "Label": self.label, "RunAtLoad": True, "KeepAlive": True, "ProcessType": "Interactive",
            "ProgramArguments": [exe, "up", "--foreground", "--bundle", str(self.root)],
            "StandardOutPath": f"/tmp/{name}.log", "StandardErrorPath": f"/tmp/{name}.log"}))

    def version(self):
        return subprocess.check_output([self.exe, "--version"], text=True).strip()

    def load(self):
        subprocess.run(["launchctl", "bootstrap", DOMAIN, str(self.plist)], check=True)

    def described(self):
        try:
            return json.loads((self.root / "state/daemon.json").read_text())
        except (OSError, ValueError):
            return {}

    def running(self):
        """Any HTTP answer from the daemon's own address counts, as it does for the minder."""
        addr = self.described().get("addr")
        if not addr:
            return False
        try:
            with urllib.request.urlopen(f"http://{addr}/v1/health", timeout=8):
                return True
        except urllib.error.HTTPError:
            return True
        except OSError:
            return False

    def pid(self):
        return self.described().get("pid")

    def minder(self):
        return subprocess.run(["launchctl", "print", f"{DOMAIN}/{self.label}.minder"], capture_output=True).returncode == 0


def until(seconds, test):
    end = time.time() + seconds
    while time.time() < end:
        if test():
            return True
        time.sleep(2)
    return False


results = []
def check(what, ok):
    results.append(bool(ok))
    say("PASS" if ok else "FAIL", what)


AGENTS.mkdir(parents=True, exist_ok=True)
old, new = Agent("before", sys.argv[1]), Agent("after", sys.argv[2])
for agent in (old, new):
    agent.release = agent.version()
    say(agent.name, agent.release)
    agent.load()
    check(f"{agent.name}: the service answers", until(90, agent.running))
    until(20, agent.minder)
    agent.first = agent.pid()
    say(agent.name, "pid", agent.first, "minder loaded:", agent.minder())
check("only the fixed release has a minder", new.minder() and not old.minder())
time.sleep(130)
pids = {agent.name: agent.pid() for agent in (old, new)}
check("a healthy one is left alone", new.running() and old.running())
for agent in (old, new):
    say(agent.name, "about to freeze", agent.pid(), agent.version())
    check(f"{agent.name}: still its own release and its first process",
          agent.version() == agent.release and agent.pid() == agent.first)

froze = time.time()
for agent in (old, new):
    os.kill(pids[agent.name], signal.SIGSTOP)
say("both frozen")
check("neither answers", not old.running() and not new.running())
back = until(900, new.running)
say(f"the fixed one answered after {time.time() - froze:.0f} s")
check("the fixed one came back by itself", back)
check("as a new process", new.pid() != pids["after"])
job = subprocess.run(["launchctl", "print", f"{DOMAIN}/{new.label}"], capture_output=True, text=True).stdout
check("which launchd runs", f"pid = {new.pid()}" in job)
answered = 0
stays = new.pid()
for _ in range(30):
    answered += new.running()
    time.sleep(6)
check(f"it stayed back: {answered} of 30 looks, same process", answered == 30 and new.pid() == stays)
check("the older release is still frozen, as the same process",
      not old.running() and old.pid() == pids["before"] and old.version() == old.release)
print((new.root / "state/minder.log").read_text() if (new.root / "state/minder.log").exists() else "no minder.log")

out = subprocess.run([new.exe, "down", "--bundle", str(new.root)], capture_output=True, text=True)
say("down:", out.stdout.strip() or out.stderr.strip())
time.sleep(150)
check("stopped on purpose, it stays stopped", not new.running())
try:
    os.kill(pids["before"], signal.SIGKILL)
except ProcessLookupError:
    say("the older process had already gone")
sys.exit(0 if all(results) else 1)
