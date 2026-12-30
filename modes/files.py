"""#4097: with a private daemon (umask 077), who can read what each file tool makes in a checkout? Do the agent's own files stay private?"""
import os, platform, stat, tempfile
from kit import *
tag = tuple(int(n) for n in TAG.split("-", 1)[1].split("."))
fixed = tag >= (2, 0, 48)
res, wrong = {}, []
mode = lambda p: oct(stat.S_IMODE(p.lstat().st_mode))[2:] if p.exists() else "missing"
def tell(w, words, steps, level):
    """Someone at a terminal asks. A chat's own turn holds no file tools since v2-2.0.48: it hands the work off."""
    start = len(w.model.requests)
    mine = lambda r: words in "\n".join(L.message_text(m) for m in r.messages if m.get("role") == "user")
    w.model.add_sequence(words, lambda r: mine(r) and r.final_role() in ("user", "tool"), [L.Reply(tool_name=t, tool_args=a) for t, a in steps] + [L.Reply(text="All done.")])
    w.model.rules.insert(0, w.model.rules.pop())
    code, _, text = w.run_cli("run-turn", "--json", "--session", "terminal", "--trust", level, "--message", words, timeout=90)
    if code: say("the turn ended with", code, text[:800])
    seen = [r for r in w.model.requests[start:] if mine(r)]
    return [L.message_text(m) for m in (seen[-1].messages if seen else []) if m.get("role") == "tool"][-len(steps):]
def body(mask, level):
    name, was = f"{mask:03o}-{level}", os.umask(mask)
    try:
        with L.World("m" + name, ctx) as w:
            trust(w, level); w.start()
            base = Path(tempfile.mkdtemp()).resolve() if level == "family" else w.bundle / "work"
            repo = base / "checkout"; (repo / ".git").mkdir(parents=True, exist_ok=True)
            for n, m in (("script.sh", 0o755), ("private.txt", 0o600)): (repo / n).write_text("one\n"); os.chmod(repo / n, m)
            patch = lambda *lines: {"patch": "\n".join(["*** Begin Patch", *lines, "*** End Patch", ""])}
            move = lambda a, b: ("apply_patch", patch(f"*** Update File: {repo / a}", f"*** Move to: {repo / b}", "@@", "-one", "+two"))
            steps = [("write_file", {"path": str(repo / "new/deep/written.txt"), "content": "hi\n"}), ("append_file", {"path": str(repo / "appended.txt"), "content": "hi\n"}),
                     ("apply_patch", patch(f"*** Add File: {repo / 'patched/added.txt'}", "+hi")), move("script.sh", "moved.sh"), move("private.txt", "still-private.txt"),
                     ("shell", {"command": f"cd {repo} && echo hi > by-shell.txt"})]
            own = ["note.md", "diary/today.md"] if level == "family" else []
            steps += [("write_file", {"path": str(w.bundle / o), "content": "mine\n"}) for o in own]
            out = tell(w, "Please make these files", steps, level)
            closed = "600" if mask == 0o077 else "644"; shut = "700" if mask == 0o077 else "755"
            f, d = ("644", "755") if fixed else (closed, shut)
            want = {"new": d, "new/deep": d, "new/deep/written.txt": f, "appended.txt": f, "patched": d, "patched/added.txt": f, "moved.sh": "755", "still-private.txt": "600", "by-shell.txt": "644"}
            # Before the fix a moved file was made afresh, so what it got then is only recorded.
            loose = set() if fixed else {"moved.sh", "still-private.txt"}
            got = {n: mode(repo / n) for n in want}
            mine = {o: mode(w.bundle / o) for o in own}
            wants_mine = {o: closed for o in own}
            keep = [p for p in w.state.rglob("*") if p.suffix in (".db", ".token", ".key") or p.name == "daemon.json"]
            state = {str(p.relative_to(w.state)): mode(p) for p in sorted(keep)}
            bad = {n: (got[n], want[n]) for n in want if got[n] != want[n] and n not in loose} | {o: (mine[o], wants_mine[o]) for o in own if mine[o] != wants_mine[o]}
            if mask == 0o077: bad |= {n: (m, "private") for n, m in state.items() if int(m, 8) & 0o077}
            if not state: bad["state"] = ("nothing found", "some")
            res[name] = {"tools said": [o[:200] for o in out], "checkout": got, "the agent's own": mine, "state": state, "not as expected": bad}
            say(name, json.dumps(res[name], indent=1)); wrong.extend(f"{name} {n}: {v}" for n, v in bad.items())
    except Exception as e:
        say(name, "could not run:", repr(e)[:1500]); wrong.append(f"{name} did not run")
    finally: os.umask(was)
for mask, level in ((0o077, "family"), (0o077, "friend"), (0o022, "family")): body(mask, level)
save("result.json", res)
say(platform.system(), "as expected" if not wrong else "NOT as expected: " + "; ".join(wrong)); sys.exit(bool(wrong))
