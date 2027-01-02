"""Probe only, never merged: do a published ouro-v2's own turns bring back the note that matters?

Each question is one live `run-turn` in a fresh copy of a made-up agent whose diary is a year of
20,000 lines. What counts is the needed line inside a tool result of that turn."""
import json, os, re, shutil, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).parent
TODAY = 1_797_724_800
MASK = (1 << 64) - 1
SEARCH = {"look_up", "recall_memory"}


class Dice:
    """The same dice as the earlier probe's, so it's the same pile."""
    def __init__(self, seed): self.x = seed
    def below(self, n):
        self.x ^= (self.x << 13) & MASK
        self.x ^= self.x >> 7
        self.x ^= (self.x << 17) & MASK
        return self.x % n
    def pick(self, some): return some[self.below(len(some))]


def day_of(s): return time.strftime("%Y-%m-%d", time.gmtime(s))
def plain(t): return " ".join(t.split())


def pile(cases):
    of, dice, noise = json.loads((HERE / "noise-2.json").read_text()), Dice(30_303), set()
    while len(noise) < 20_000:
        line, rest = "", dice.pick(of["templates"])
        while "{" in rest:
            before, after = rest.split("{", 1)
            slot, after = after.split("}", 1)
            line += before + dice.pick(of["slots"][slot])
            rest = after
        noise.add(line + rest)
    days = {}
    for line in sorted(noise):
        days.setdefault(day_of(TODAY - (1 + dice.below(353)) * 86_400), []).append([line])
    for case in cases:
        day = days.setdefault(case["day"], [])
        day.insert(dice.below(len(day) + 1), case["before"] + [case["needed"]])
    return {day: "\n".join(sum(lines, [])) for day, lines in days.items()}


def env(home):
    keep = {k: os.environ[k] for k in ("PATH", "LANG") if k in os.environ}
    keep |= {"HOME": str(home), "TZ": "UTC"}
    if os.environ.get("FAKE_LIB"):
        keep |= {"LD_PRELOAD": os.environ["FAKE_LIB"], "FAKETIME": "@2026-12-20 09:00:00",
                 "FAKETIME_DONT_FAKE_MONOTONIC": "1", "NO_FAKE_STAT": "1", "FAKETIME_NO_CACHE": "1"}
    return keep


def ouro(binary, home, *args, stdin="", limit=420):
    return subprocess.run([binary, *args], input=stdin, text=True, capture_output=True,
                          env=env(home), cwd=home, timeout=limit)


def make(binary, root, target, days, inner=None):
    bundle = root / "bea.ouro"
    lane = {"provider": target["provider"], "model": target["model"]}
    files = {"agent.json": json.dumps({"name": "bea", "outward": lane, "inner": inner or lane,
                                       "senses": {"cli": {"enabled": True}}}),
             "psyche/SOUL.md": "You are Bea, assistant to the person who writes to you. You keep a diary of what you hear.\n",
             "habits/heartbeat.md": "---\nstatus: paused\n---\nNothing scheduled.\n"}
    files |= {f"desk/_record/diary/{day}.md": text + "\n" for day, text in days.items()}
    for name, text in files.items():
        (bundle / name).parent.mkdir(parents=True, exist_ok=True)
        (bundle / name).write_text(text)
    made = ouro(binary, root, "run-turn", "--bundle", str(bundle), "--local", "--synthetic",
                "--session", "setup", "--message", "hello", "--json")
    assert made.returncode == 0, made.stdout + made.stderr
    shutil.rmtree(bundle / "state/sessions", ignore_errors=True)
    return bundle


def say(target, text):
    return text.replace(target["credential"], "[credential]")


def turn(binary, work, base, target, ask, needed, name):
    home = work / name
    shutil.copytree(base.parent, home)
    bundle, began = home / "bea.ouro", time.monotonic()
    for attempt in range(6):
        try:
            ran = ouro(binary, home, "run-turn", "--bundle", str(bundle), "--local", "--trust",
                       "family", "--session", "ask", "--credential-stdin", "--message", ask,
                       "--json", stdin=target["credential"])
        except subprocess.TimeoutExpired:
            return {"failed": "no answer in 7 minutes"}
        if ran.returncode == 0 or not re.search(r"rate.?limit|429", ran.stdout + ran.stderr, re.I):
            break
        time.sleep(60)
        shutil.rmtree(home)
        shutil.copytree(base.parent, home)
    saved = list((bundle / "state/sessions").glob("*.history.json"))
    if ran.returncode or not saved:
        shutil.rmtree(home)
        return {"failed": say(target, (ran.stdout + ran.stderr)[-600:])}
    start, calls, out = plain(needed)[:60], {}, []
    for message in json.loads(saved[0].read_text()):
        for block in message.get("content") or []:
            if block.get("type") == "tool_use":
                calls[block["id"]] = block
            elif block.get("type") == "tool_result":
                body = block.get("content")
                body = body if isinstance(body, str) else json.dumps(body, ensure_ascii=False)
                call = calls.get(block.get("tool_use_id"), {})
                one = {"tool": call.get("name"), "input": call.get("input")}
                try:
                    reply = json.loads(body)
                    hits = [plain(h.get("snippet", "")) for h in reply["hits"]]
                    one |= {"order": reply.get("order"), "searched": reply.get("searched"),
                            "shown": len(hits),
                            "place": next((i + 1 for i, h in enumerate(hits) if start in h), None)}
                except (ValueError, KeyError, TypeError, AttributeError):
                    one["raw"] = None if call.get("name") not in SEARCH else body[:400]
                one["has"] = bool(one.get("place")) or start in plain(body.replace("\\n", " ").replace('\\"', '"'))
                out.append(one)
    shutil.rmtree(home)
    answer = json.loads(ran.stdout)["data"]
    return {"calls": out, "text": say(target, answer.get("text") or ""), "status": answer.get("status"),
            "seconds": round(time.monotonic() - began)}


def main():
    binary, label, which, only = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    secrets_file = Path(sys.argv[5])
    secrets = json.loads(secrets_file.read_text())
    secrets_file.unlink()
    entries = secrets.get("providerContract") or [secrets["providerCheck"]]
    targets = []
    for e in entries:
        c = e.get("config") or {}
        provider = {"copilot": "github-copilot", "openai-compat": "openai"}.get(e["provider"], e["provider"])
        keys = ("githubToken", "token") if provider == "github-copilot" else ("apiKey", "setupToken", "token", "oauthAccessToken")
        token = next((c[k].strip() for k in keys if (c.get(k) or "").strip()), None)
        base = c.get("baseUrl") or c.get("base_url")
        if token and provider == "github-copilot" and base:
            token = json.dumps({"token": token, "baseUrl": base})
        if token:
            targets.append({"provider": provider, "model": e["model"], "credential": token})
    print("Models:", ", ".join(t["model"] for t in targets), flush=True)
    target = next((t for t in targets if which in t["model"]), None)
    if not target:
        sys.exit(f"no model named like {which}")
    work = Path(os.environ["RUNNER_TEMP"]) / "trial"
    work.mkdir()
    version = ouro(binary, work, "--version").stdout.strip()
    cases = json.loads((HERE / "cases-2.json").read_text())["cases"]
    days = pile(cases)
    base = make(binary, work / "base", target, days)
    chosen = cases if not only else cases[:: max(1, len(cases) // only)][:only]
    print(f"\n### {label}: {version}, {target['model']}, {len(chosen)} questions, "
          f"{sum(t.count(chr(10)) + 1 for t in days.values())} diary lines\n")
    print("| question | kind | searches | found at | found by another tool | searched without a model | seconds |")
    print("|---|---|---|---|---|---|---|", flush=True)

    first = turn(binary, work, base, target, chosen[0]["ask"], chosen[0]["needed"], "first")
    if "failed" in first and os.environ.pop("FAKE_LIB", ""):
        print(f"\nWith the clock set to the pile's day a turn failed, so these ran on the real date: {first['failed'][:300]}\n", flush=True)

    def one(case):
        return case, turn(binary, work, base, target, case["ask"], case["needed"], case["id"])
    score, kept = {}, []
    with ThreadPoolExecutor(int(os.environ.get("WORKERS", "3"))) as pool:
        for case, got in pool.map(one, chosen):
            kept.append({"id": case["id"], "lang": case["lang"], "warning": case["warning"], **got})
            kind = case["lang"] + (" warning" if case["warning"] else "")
            searches = [c for c in got.get("calls", []) if c["tool"] in SEARCH]
            hit = any(c["has"] for c in searches)
            other = sorted({str(c["tool"]) for c in got.get("calls", []) if c["has"]} - SEARCH)
            lesser = sum("didn't answer" in (c.get("searched") or "") or "not asked" in (c.get("searched") or "") for c in searches)
            for k in [case["lang"]] + ([kind] if case["warning"] else []):
                row = score.setdefault(k, [0] * 6)
                for i, yes in enumerate([True, "failed" in got, bool(searches), hit, bool(other) and not hit, lesser > 0]):
                    row[i] += yes
            places = ", ".join(f"{c.get('place') or 'yes'} of {c.get('shown')}" for c in searches if c["has"])
            print(f"| {case['id']} | {kind} | {len(searches)} | {places or 'no'} | {', '.join(other) or '-'} | {lesser} | "
                  f"{got.get('seconds', 'FAILED ' + got.get('failed', '').replace('|', '/').replace(chr(10), ' ')[:300])} |", flush=True)
    print("\n| questions | asked | turn failed | searched | found by its search | only by another tool | a search went without the model |")
    print("|---|---|---|---|---|---|---|")
    for k, row in sorted(score.items()):
        print(f"| {k} | " + " | ".join(map(str, row)) + " |")
    Path(os.environ["RUNNER_TEMP"], "turns.json").write_text(json.dumps(kept, ensure_ascii=False, indent=1))

    # The model that reads can't be reached, while the one that talks can.
    if os.environ.get("NO_READER"):
        cut = make(binary, work / "cut", target, days, {"provider": "openai" if target["provider"] != "openai" else "anthropic", "model": "gpt-6.1-sol"})
        for case in [c for c in cases if c["warning"]][:3]:
            got = turn(binary, work, cut, target, case["ask"], case["needed"], "cut-" + case["id"])
            for c in got.get("calls", [{"tool": "none", "searched": got.get("failed")}]):
                if c["tool"] in SEARCH or c["tool"] == "none":
                    print(f"\nReading model out of reach, {case['id']}: shown {c.get('shown')}, needed note at {c.get('place')}; it says: {c.get('searched')}")

    tools = {}
    for got in kept:
        for c in got.get("calls", []):
            tools[str(c["tool"])] = tools.get(str(c["tool"]), 0) + 1
    print("\nTools used:", json.dumps(tools))
    print("\nWhat the searches said of themselves:", json.dumps(sorted({str(c.get(k))[:200] for g in kept for c in g.get("calls", []) if c["tool"] in SEARCH for k in ("order", "searched", "raw") if c.get(k)})[:12]))
    if sum("failed" in g for g in kept) * 2 > len(kept) or not tools.keys() & SEARCH:
        sys.exit("too many turns failed, or none searched: fix the trial before believing it")


main()
