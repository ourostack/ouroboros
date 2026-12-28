#!/usr/bin/env python3
"""The mixed-install evaluation for ourostack/ouroboros#4157: `ouro` (v1, packed and installed from this commit) and
`ouro-v2` (built from it) answering `move` and `presence`, on made-up agents in throwaway homes.

    python3 probe/mixed_install.py <installed ouro> <built ouro-v2>

Each check prints PASS or FAIL with what it saw, and the run exits 1 if any failed. Every command runs with HOME and
TMPDIR in its own temporary folder and no OURO_* variable from the runner, through `sh -c` as a pasted line would.
"""

import hashlib
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

OURO = Path(sys.argv[1]).absolute()
V2 = Path(sys.argv[2]).resolve()
NODE_DIR = str(Path(shutil.which("node")).resolve().parent)
SYSTEM = "/usr/bin:/bin:/usr/sbin:/sbin"
NO_ROSTER = "need no roster, home or handoff"
failed, summary, v2_changes, v1_changes = [], [], [], {}


def check(name, ok, saw=""):
    print(("PASS " if ok else "FAIL ") + name)
    if saw:
        print("    " + str(saw).strip().replace("\n", "\n    "))
    summary.append(("PASS" if ok else "FAIL", name))
    if not ok:
        failed.append(name)


def snapshot(root):
    """Every folder, file and link under root, with what each file holds."""
    found = {}
    for path in sorted(Path(root).rglob("*")):
        rel = str(path.relative_to(root))
        if path.is_symlink():
            found[rel] = "link:" + os.readlink(path)
        elif path.is_dir():
            found[rel] = "dir"
        else:
            found[rel] = hashlib.sha256(path.read_bytes()).hexdigest()
    return found


def v2_agent(root, name):
    root.mkdir(parents=True)
    lane = {"provider": "synthetic", "model": "m1"}
    agent = {"name": name, "enabled": True, "humanFacing": lane, "agentFacing": lane, "senses": {"cli": {"enabled": True}}}
    (root / "agent.json").write_text(json.dumps(agent))
    (root / "bundle-meta.json").write_text(json.dumps({"engine": "rust-v2"}))
    (root / "psyche").mkdir()
    (root / "psyche" / "SOUL.md").write_text("I keep promises.")
    return root


def v1_agent(root, name):
    root.mkdir(parents=True)
    lane = {"provider": "anthropic", "model": "m"}
    vault = {"email": "a@ouro.bot", "serverUrl": "https://vault.ouro.bot"}
    (root / "agent.json").write_text(json.dumps({"name": name, "version": 2, "enabled": True, "outward": lane, "inner": lane, "vault": vault}))
    return root


class Home:
    """A throwaway home with ~/AgentBundles, and two PATHs: one with both programs, one with ouro-v2 alone."""

    def __init__(self, label):
        self.root = Path(tempfile.mkdtemp(prefix=f"mix-{label}-")).resolve()
        self.home = self.root / "home"
        self.bundles = self.home / "AgentBundles"
        self.bundles.mkdir(parents=True)
        both, alone = self.root / "both", self.root / "v2-alone"
        both.mkdir()
        alone.mkdir()
        (both / "ouro").symlink_to(OURO)
        (both / "ouro-v2").symlink_to(V2)
        (alone / "ouro-v2").symlink_to(V2)
        self.paths = {True: f"{both}:{NODE_DIR}:{SYSTEM}", False: f"{alone}:{SYSTEM}"}

    def run(self, line, v1=True, cwd=None):
        """Runs one command line through sh, as a person would paste it."""
        env = {k: v for k, v in os.environ.items() if not k.startswith("OURO") and k not in ("GIT_DIR", "GIT_WORK_TREE")}
        env.update(HOME=str(self.home), USERPROFILE=str(self.home), TMPDIR=str(self.root), PATH=self.paths[v1], NO_COLOR="1")
        p = subprocess.run(["sh", "-c", line], env=env, cwd=str(cwd or self.home), capture_output=True, text=True,
                           timeout=300, stdin=subprocess.DEVNULL)
        return p.returncode, p.stdout, p.stderr

    def refusal(self, line, v1=False, cwd=None):
        """Runs a line that should only answer, and keeps what it changed in the home."""
        before = snapshot(self.home)
        code, out, err = self.run(line, v1=v1, cwd=cwd)
        after = snapshot(self.home)
        diff = sorted(k for k in set(before) | set(after) if before.get(k) != after.get(k))
        if v1:
            v1_changes[line] = diff
        else:
            v2_changes.append((line, diff))
        return code, out, err


def answer(out):
    try:
        return json.loads(out)
    except ValueError:
        return {}


def next_line(out):
    steps = answer(out).get("next") or []
    return steps[0]["command"] if steps else None


def argv(line):
    return shlex.split(line) if line else []


def doctor_reaches(h, line, expect_name, cwd=None):
    """Runs a suggested `ouro-v2 doctor …` line through sh with no ouro on PATH, and the same selector with
    `bundle inspect`: it reaches the agent when doctor answers with its copies line and the selector names that agent."""
    if not line or not line.startswith("ouro-v2 doctor "):
        return False, f"no doctor line: {line!r}"
    code, out, err = h.run(line + " --json", v1=False, cwd=cwd)
    lines = answer(out).get("data", {}).get("lines") or []
    copies = [l for l in lines if l.get("area") == "copies"]
    inspect = line.replace("ouro-v2 doctor ", "ouro-v2 bundle inspect ", 1) + " --json"
    icode, iout, ierr = h.run(inspect, v1=False, cwd=cwd)
    who = (answer(iout).get("target") or {}).get("id")
    ok = code == 3 and bool(copies) and who == expect_name
    return ok, f"`{line}` exit {code}, copies: {copies[0]['says'] if copies else '(none) ' + err[:200]}; inspect names {who!r} (exit {icode})"


# 1. An agent on ouro-v2, asked of each program: each names a doctor line, and that line reaches the agent's copies.
h = Home("one")
v2_agent(h.bundles / "slugger.ouro", "slugger")
v1_agent(h.bundles / "oldie.ouro", "oldie")

code, out, err = h.refusal("ouro move slugger here", v1=True)
said = out + err
check("1a `ouro move slugger here`: v1 refuses and names `ouro doctor --agent slugger`",
      code != 0 and "slugger runs on ouro-v2" in said and "ouro doctor --agent slugger" in said, f"exit {code}: {said.strip()[:400]}")
code, out, err = h.run("ouro doctor --agent slugger")
said = out + err
check("1b v1's line `ouro doctor --agent slugger` reaches slugger's copies line",
      "copies" in said.lower() and "slugger" in said, f"exit {code}: {said.strip()[:1200]}")
code, out, err = h.refusal("ouro-v2 move slugger here --json")
line = next_line(out)
check("1c `ouro-v2 move slugger here` with no ouro on PATH: names `ouro-v2 doctor --agent slugger`",
      code == 2 and line == "ouro-v2 doctor --agent slugger" and NO_ROSTER in out, f"exit {code}, next {line!r}")
ok, saw = doctor_reaches(h, line, "slugger")
check("1d that line, with no ouro on PATH, reaches slugger's copies line", ok, saw)
code, out, err = h.refusal("ouro-v2 move slugger here")
check("1e as text, the answer is one line on stderr with the doctor line",
      code == 2 and NO_ROSTER in err and "`ouro-v2 doctor --agent slugger`" in err and not out, err.strip())

# 2. An agent on v1: ouro-v2 names v1's command, and v1 runs that very line.
code, out, err = h.refusal("ouro-v2 presence join --agent oldie --role always-on --json")
line = next_line(out)
check("2a `ouro-v2 presence join --agent oldie --role always-on`: names `ouro presence join --role always-on --agent oldie`",
      code == 2 and line == "ouro presence join --role always-on --agent oldie", f"exit {code}, next {line!r}")
code, out, err = h.run(line or "false")
roster = json.loads((h.bundles / "oldie.ouro" / "agent.json").read_text()).get("presence") or {}
check("2b v1 runs that line: oldie's roster lists this machine as always-on",
      code == 0 and "oldie's roster" in out and any(m.get("role") == "always-on" for m in roster.get("machines", [])),
      f"exit {code}: {(out + err).strip()[:400]}; roster {roster}")
code, out, err = h.refusal("ouro-v2 presence status --agent oldie --json")
line = next_line(out)
check("2c `ouro-v2 presence status --agent oldie --json`: names `ouro presence status --json --agent oldie`",
      code == 2 and line == "ouro presence status --json --agent oldie", f"exit {code}, next {line!r}")
code, out, err = h.run(line or "false")
check("2d v1 runs that line and answers in JSON", code == 0 and bool(answer(out)), f"exit {code}: {(out + err).strip()[:300]}")

# 3. presence location: v1 saves it; ouro-v2 leaves the saved file as it was; v1 refuses a flag as the place.
h3 = Home("location")
v2_agent(h3.bundles / "slugger.ouro", "slugger")
v1_agent(h3.bundles / "oldie.ouro", "oldie")
saved = h3.home / ".ouro-cli" / "presence.json"
code, out, err = h3.run("ouro presence location office")
check("3a `ouro presence location office`: saved, and says only agents on v1 read it",
      code == 0 and saved.exists() and json.loads(saved.read_text()).get("location") == "office" and "Only agents on v1" in out,
      f"exit {code}: {(out + err).strip()}; file {saved.read_text() if saved.exists() else '(none)'}")
held = saved.read_bytes() if saved.exists() else b""
for line in ("ouro-v2 presence location office", "ouro-v2 presence location home --json"):
    code, out, err = h3.refusal(line)
    check(f"3b `{line}`: saves nothing, says so, and presence.json is byte-for-byte the same",
          code == 2 and "nothing was saved" in out + err and saved.read_bytes() == held, f"exit {code}: {(out + err).strip()[:300]}")
code, out, err = h3.refusal("ouro presence location --json", v1=True)
check("3c `ouro presence location --json`: refused, and the saved place stays office",
      code != 0 and "Usage: ouro presence" in out + err and saved.read_bytes() == held, f"exit {code}: {(out + err).strip()[:300]}")

# 4. What the tests can't fully cover.
# 4a/4b: a bundle whose path has a space and a quote, given absolute and relative.
kept = h.home / "kept"
odd = v2_agent(kept / "it's here" / "odd.ouro", "odd")
code, out, err = h.refusal(f"ouro-v2 presence status --bundle {shlex.quote(str(odd))} --json")
line = next_line(out)
check("4a a path with a space and a quote: the doctor line names it, quoted for a shell",
      code == 2 and argv(line) == ["ouro-v2", "doctor", "--bundle", str(odd)], f"exit {code}, next {line!r}")
ok, saw = doctor_reaches(h, line, "odd")
check("4a that line, pasted into a shell, reaches odd", ok, saw)
relative = shlex.quote("./it's here/odd.ouro")
code, out, err = h.refusal(f"ouro-v2 presence status --bundle {relative} --json", cwd=kept)
line = next_line(out)
given = argv(line)[3:4]
check("4b a relative --bundle: the doctor line names an absolute path to the same folder",
      code == 2 and argv(line)[:3] == ["ouro-v2", "doctor", "--bundle"] and bool(given) and Path(given[0]).is_absolute()
      and Path(given[0]).resolve() == odd.resolve(), f"exit {code}, next {line!r}")
ok, saw = doctor_reaches(h, line, "odd", cwd=h.root)
check("4b that line, run from another folder, reaches odd", ok, saw)

# 4c: same-named agents in two folders, both ways round.
v2_agent(h.bundles / "twin.ouro", "twin-home")
other_twin = v1_agent(h.home / "other" / "twin.ouro", "twin-away")
code, out, err = h.refusal("ouro-v2 move twin here --json")
line = next_line(out)
ok, saw = doctor_reaches(h, line, "twin-home")
check("4c `ouro-v2 move twin here`: the doctor line reaches the twin on ouro-v2 in ~/AgentBundles",
      code == 2 and line == "ouro-v2 doctor --agent twin" and ok, f"next {line!r}; {saw}")
code, out, err = h.refusal(f"ouro-v2 presence status --bundle {shlex.quote(str(other_twin))} --json")
v = answer(out)
msg = (v.get("error") or {}).get("message", "")
check("4c the twin on v1 kept elsewhere: no v1 line, since v1's `--agent twin` would reach the other twin",
      code == 2 and v.get("next") == [] and "runs on v1" in msg and "isn't there" in msg and "`ouro presence" not in msg, f"exit {code}: {msg}")
code, out, err = h.refusal("ouro move twin here", v1=True)
check("4c `ouro move twin here`: v1 takes the twin in ~/AgentBundles, which runs on ouro-v2",
      code != 0 and "twin runs on ouro-v2" in out + err, f"exit {code}: {(out + err).strip()[:300]}")
v1_agent(h.bundles / "pair.ouro", "pair-home")
away = v2_agent(h.home / "away" / "pair.ouro", "pair-away")
code, out, err = h.refusal(f"ouro-v2 presence status --bundle {shlex.quote(str(away))} --json")
line = next_line(out)
ok, saw = doctor_reaches(h, line, "pair-away")
check("4c the pair on ouro-v2 kept elsewhere: the doctor line keeps its path and reaches it",
      code == 2 and argv(line) == ["ouro-v2", "doctor", "--bundle", str(away)] and ok, f"next {line!r}; {saw}")
code, out, err = h.refusal("ouro-v2 presence status --agent pair --json")
line = next_line(out)
code2, out2, err2 = h.run(line or "false")
check("4c `--agent pair`: the pair on v1 in ~/AgentBundles, with a v1 line that v1 runs",
      code == 2 and line == "ouro presence status --json --agent pair" and code2 == 0, f"next {line!r}; v1 exit {code2}: {(out2 + err2).strip()[:300]}")

# 4d: a folder whose name differs from `name` in agent.json.
v2_agent(h.bundles / "foo.ouro", "bar")
for typed in ("foo", "bar"):
    code, out, err = h.refusal(f"ouro-v2 move {typed} here --json")
    line = next_line(out)
    ok, saw = doctor_reaches(h, line, "bar")
    msg = ((answer(out).get("error") or {}).get("message") or "")[:200]
    check(f"4d `ouro-v2 move {typed} here` (folder foo.ouro, name bar): the doctor line reaches it", code == 2 and ok, f"next {line!r}; says {msg}; {saw}")

# 4e: fleet.json, with an entry for an agent here, one only on another machine, and two on v1.
h5 = Home("fleet")
here = v2_agent(h5.bundles / "slugger.ouro", "slugger")
v1_agent(h5.bundles / "oldie.ouro", "oldie")
(h5.home / ".ouro-cli").mkdir()
(h5.home / ".ouro-cli" / "fleet.json").write_text(json.dumps({"agents": [
    {"agent": "slugger", "ssh": "elsewhere"},
    {"agent": "ghost", "ssh": "old-mac"},
    {"agent": "butler", "ssh": "unraid", "engine": "v1"},
    {"agent": "oldie", "ssh": "unraid", "engine": "v1"},
]}))
code, out, err = h5.refusal("ouro-v2 move slugger here --json")
line = next_line(out)
ok, saw = doctor_reaches(h5, line, "slugger")
check("4e slugger here and in fleet.json on `elsewhere`: the doctor line names this bundle's path and reaches it",
      code == 2 and argv(line) == ["ouro-v2", "doctor", "--bundle", str(here)] and ok, f"next {line!r}; {saw}")
code, out, err = h5.refusal("ouro-v2 move ghost here --json")
msg = (answer(out).get("error") or {}).get("message", "")
check("4e ghost only in fleet.json, on old-mac: names `ouro-v2 doctor --agent ghost`, which reaches it there (not run: it would ssh)",
      code == 2 and next_line(out) == "ouro-v2 doctor --agent ghost" and "old-mac" in msg, f"exit {code}: {msg}")
code, out, err = h5.refusal("ouro-v2 move butler here --json")
check("4e butler only in fleet.json, on v1: not found here, and no doctor line",
      code == 1 and (answer(out).get("error") or {}).get("code") == "agent_not_found" and not next_line(out), f"exit {code}: {out.strip()[:300]}")
code, out, err = h5.refusal("ouro-v2 presence status --agent oldie --json")
check("4e oldie here and in fleet.json on v1: the bundle here, with v1's line",
      code == 2 and next_line(out) == "ouro presence status --json --agent oldie", f"exit {code}, next {next_line(out)!r}")
code, out, err = h5.run("ouro doctor --agent slugger")
check("4e v1's `ouro doctor --agent slugger` checks the bundle here, whatever fleet.json says", "copies" in (out + err).lower(), f"exit {code}: {(out + err).strip()[:600]}")

# 5. No refusal wrote anything: every ouro-v2 answer above, with the home compared before and after each.
wrote = [(line, diff) for line, diff in v2_changes if diff]
check(f"5 none of ouro-v2's {len(v2_changes)} answers changed a file or folder in its home", not wrote, "\n".join(f"{l}: {d}" for l, d in wrote))
for line, diff in v1_changes.items():
    print(f"   v1 `{line}` changed: {diff or 'nothing'}")

print(f"\nouro: {OURO} ({OURO.resolve()})\nouro-v2: {V2}")
if os.environ.get("GITHUB_STEP_SUMMARY"):
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:
        f.write(f"## Mixed install ({sys.platform})\n\n" + "\n".join(f"- {s} {n}" for s, n in summary) + "\n")
print(f"\n{len(summary) - len(failed)} passed, {len(failed)} failed")
sys.exit(1 if failed else 0)
