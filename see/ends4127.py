"""#4127: a tool server's sign-in that ends. Made-up agents, a stand-in tool server and model."""
import base64
import datetime
import json
import os
import pathlib
import re
import subprocess
import tempfile
import time

from lib import Agent, log, result, run_all, text_of, until

SERVER = pathlib.Path(__file__).with_name("server.py").resolve()


def says(file, hours=None, **more):
    said = {"authenticated": True, **more}
    if hours is not None:
        at = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(hours=hours)
        said["signInEndsAt"] = at.strftime("%Y-%m-%dT%H:%M:%SZ")
    file.write_text(json.dumps(said))


def agent(file, sync=None):
    """An agent named twin, with the tool server `recipes`, signed in to its model through a stand-in `secret-tool`."""
    a = Agent(name="twin", senses=False)
    c = json.loads(a.cred.read_text())
    c["token"] = "gho_madeup"
    a.cred.write_text(json.dumps(c))
    tools = a.home / "bin"
    tools.mkdir()
    f = tools / "secret-tool"
    f.write_text(f"#!/bin/sh\n[ \"$1\" = lookup ] || exit 0\ncase \"$*\" in *econd*) exit 1;; *opilot*) cat {a.cred};; *) exit 1;; esac\n")
    f.chmod(0o755)
    a.env["PATH"] = f"{tools}:" + a.env["PATH"]
    j = json.loads((a.root / "agent.json").read_text())
    j["mcpServers"] = {"recipes": {"command": "python3", "args": [str(SERVER), str(file)]}}
    if sync:
        j["sync"] = {"enabled": True, "remote": "origin"}
    (a.root / "agent.json").write_text(json.dumps(j, indent=1))
    return a


def report(a, *more):
    raw = a.ouro("doctor", "--probe", "--json", *more, limit=240)
    try:
        return json.loads(raw[raw.index("{"):])["data"]
    except (ValueError, KeyError):
        log("doctor gave no report:", raw[-1500:])
        return {}


def lines(a):
    return [l.strip()[:600] for l in a.ouro("doctor", "--probe", limit=240).splitlines() if "recipes" in l][:6]


def told(a):
    """Every message from doctor to the agent about this sign-in, each once, without the agent's own facts."""
    seen = []
    for r in list(a.model.requests):
        for m in r["body"].get("messages", []):
            t = re.sub(r"(?s)<turn_context.*?</turn_context>", "", text_of(m)).strip()
            if m["role"] == "user" and "Doctor" in t and "recipes" in t and t not in seen:
                seen.append(t)
    return seen


def step(a, name):
    before = len(told(a))
    did = report(a, "--tell", "twin").get("told")
    time.sleep(3)
    return {"step": name, "told": did, "heard": [t[:900] for t in told(a)[before:]]}


def notice():
    d = pathlib.Path(tempfile.mkdtemp(prefix="srv-", dir="/tmp"))
    f = d / "end.json"
    says(f)
    a = agent(f)
    a.write("habits/heartbeat.md", "---\ntitle: Heartbeat\ncadence: 30s\nstatus: active\n---\nReply with one line saying the look ran.\n")
    try:
        a.start()
        a.ask("Hello", "s1")
        shown = {"doesn't say": lines(a)}
        says(f, signInEndsAt=None)
        shown["says it has no end"] = lines(a)
        says(f, 24 * 20)
        shown["ends in 20 days"] = lines(a)
        steps = [step(a, "ends in 20 days")]
        says(f, 20)
        shown["ends in 20 hours"] = lines(a)
        steps += [step(a, f"ends in 20 hours, look {n}") for n in (1, 2, 3)]
        facts = lambda: sorted({l.strip()[:700] for r in list(a.model.requests) for m in r["body"]["messages"]
                                for l in text_of(m).splitlines() if "`recipes` sign-in ends" in l and "twin mcp:" not in l})
        until("a habit that shows the date", facts, 150)
        f.write_text(json.dumps({"authenticated": False}))
        steps.append(step(a, "signed out"))
        says(f, 24 * 90)
        steps.append(step(a, "signed in again for 90 days"))
        says(f, 30)
        steps.append(step(a, "the new sign-in ends in 30 hours"))
        result("4127", "one agent", doctor=shown, steps=steps, agents_own_facts=facts()[:4], body_lines=sorted({l.strip()[:300] for r in a.model.requests for m in r["body"]["messages"] for l in text_of(m).splitlines() if l.startswith("body: ")})[:8], habit_runs=len([r for r in a.model.requests if "saying the look ran" in json.dumps(r["body"])]))
    finally:
        a.stop()
        a.tail(8)


def copies():
    d = pathlib.Path(tempfile.mkdtemp(prefix="srv-", dir="/tmp"))
    f = d / "end.json"
    says(f, 24 * 20)
    a, b = agent(f, sync=True), agent(f, sync=True)

    def git(at, *args):
        subprocess.run(["git", *args], cwd=at, check=True, capture_output=True)

    bare = d / "bundle.git"
    git(d, "init", "-q", "--bare", "-b", "main", str(bare))
    (a.root / ".gitignore").write_text("state/\n")
    key = base64.b64encode(os.urandom(32)).decode() + "\n"
    git(a.root, "init", "-q", "-b", "main")
    b.root.rename(b.home / "unused-bundle")
    for one in (a, b):
        if one is b:
            git(d, "clone", "-q", str(bare), str(b.root))
        git(one.root, "config", "user.name", "Twin")
        git(one.root, "config", "user.email", "twin@example.com")
        if one is a:
            git(a.root, "add", "-A")
            git(a.root, "commit", "-qm", "made")
            git(a.root, "remote", "add", "origin", str(bare))
            git(a.root, "push", "-qu", "origin", "main")
        one.write("state/copies.key", key).chmod(0o600)
    try:
        a.start()
        b.start()

        def see(one):
            got = report(one).get("copies")
            return isinstance(got, list) and sum(c.get("alive") is True for c in got) == 2

        met = [bool(until("the copies to see each other", lambda one=one: see(one), 240)) for one in (a, b)]
        if not all(met):
            log("copies as doctor has them:", json.dumps(report(a).get("copies"))[:1500])
        steps = []

        def both(what):
            for name, one in (("first", a), ("second", b)):
                steps.append({"copy": name, **step(one, what)})

        both("ends in 20 days")
        says(f, 20)
        for look in (1, 2, 3):
            both(f"ends in 20 hours, look {look}")
            time.sleep(75)
        says(f, 24 * 90)
        both("signed in again for 90 days")
        warned = {n: len([t for t in told(one) if "sign-in ends on" in t and "red line" in t]) for n, one in (("first", a), ("second", b))}
        result("4127", "two copies of one agent", saw_each_other=met, warned=warned, steps=steps)
    finally:
        a.stop()
        b.stop()
        a.tail(8)
        b.tail(8)


if __name__ == "__main__":
    run_all({"notice": notice, "copies": copies})
