"""Tries released fixes with made-up agents. Usage: see.py <folder with the release> <scenario>..."""
import json, os, pathlib, re, stat, subprocess, sys, threading, time, traceback
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import base
from base import Agent, BIN, ROBIN, SAM, PAT, log, until, text_of

VER = subprocess.run([BIN / "ouro-v2", "--version"], capture_output=True, text=True).stdout.strip()
OUT = pathlib.Path("/tmp/see-out"); OUT.mkdir(exist_ok=True)
LOCK = threading.Lock()
CHAT = f"iMessage;-;{ROBIN}"


def result(issue, case, **what):
    line = json.dumps({"issue": issue, "case": case, **what}, ensure_ascii=False)
    with LOCK:
        print("RESULT " + line, flush=True)
        with open(OUT / "results.jsonl", "a") as f:
            f.write(line + "\n")


def keep(name, a):
    (OUT / f"{name}.json").write_text(json.dumps([{k: v for k, v in r.items()} for r in a.model.requests], ensure_ascii=False, indent=1))
    for log_name in ("daemon.log", "sense.log"):
        if (a.home / log_name).exists():
            (OUT / f"{name}-{log_name}").write_text((a.home / log_name).read_text())


def whole(r):
    return "\n".join(text_of(m) for m in r["body"]["messages"])


def tools_said(r):
    return [text_of(m) for m in r["body"]["messages"] if m["role"] == "tool"]


# --- #4085
def card():
    head = "---\nschema_version: 1\nstatus: processing\ncreated: 2026-12-20T10:00:00Z\nupdated: 2026-12-24T10:00:00Z\n---\n"
    others = {f"desk/home/{n}/task.md": f"{head}# {n.title()}\n\n**Next step:** {t}\n" for n, t in {
        "orchids": "Repot the two orchids once the bark mix arrives from the nursery.",
        "piano": "Ask the tuner whether February suits him for the upright piano.",
        "choir": "Print the alto parts before Thursday's rehearsal in the green room.",
        "garage": "Collect the new door code from Pat and tell the courier.",
        "museum": "Book four gallery tickets for the Sunday morning slot."}.items()}
    t = "The walnut survey is over, so start the kestrel importer here now with the walnut survey results."
    quiet = "# Survey\n\n**Next step:** Wait for Sam.\n"
    entry = "# Log\n\n## 2026-12-24T09:00:00Z\n\nSend this to the second machine only once the survey there has finished:\n\n"
    cases = [
        ("four spaces, in the log", quiet, entry + f"    {t}\n", False),
        ("a tab, in the log", quiet, entry + f"\t{t}\n", False),
        ("four spaces, two paragraphs, in the log", quiet, entry + f"    Hello there from the first machine.\n\n    {t}\n", False),
        ("four spaces, in the card", f"# Survey\n\nOnce Sam has finished, send:\n\n    {t}\n\n**Next step:** Wait for Sam.\n", "# Log\n", False),
        ("indented block inside a list item", quiet, entry + f"- the message:\n\n      {t}\n", False),
        ("``` block (fixed earlier)", quiet, entry + f"```text\n{t}\n```\n", False),
        ("a list item's own text at four spaces", quiet, entry + f"1.  First point about lunch.\n\n    {t}\n", True),
        ("a plain line", quiet, entry + f"{t}\n", True)]
    for case, task, logtext, want in cases:
        a = Agent(senses=False, bundle={**others, "desk/home/survey/task.md": head + task, "desk/home/survey/log.md": logtext})
        a.model.scripts["card"] = [{"text": "Done."}]
        try:
            said = a.ask("DO:card Should I start the kestrel importer with the walnut survey results here now?", "s1")
            seen = a.model.of("card")
            text = whole(seen[0]) if seen else ""
            at = text.find("already says this about it")
            quote = text[max(0, at - 60):at + 420] if at >= 0 else None
            result("4085", case, should_quote=want, quoted=t in text, quote=quote, **({} if seen else {"error": said[-800:]}))
        finally:
            a.stop()


# --- #4460, #3771: what a turn is told
def told():
    a = Agent(senses=False)
    try:
        for trust in ("family", "friend"):
            a.model.scripts[f"t{trust}"] = [{"text": "Done."}]
            said = a.ask(f"DO:t{trust} was I charged for the kayak?", f"s-{trust}", trust)
            seen = a.model.of(f"t{trust}")
            if not seen:
                result("4460", trust, error=said[-800:]); continue
            text = whole(seen[0])
            result("4460", trust, line=re.findall(r"When something is late[^\n]*?(?:\. |$)", text)[:2])
            result("3771", trust, line=re.findall(r"When asked to check a charge[^\n]*", text)[:2],
                   shared_login_offered="shared_login" in json.dumps(seen[0]["body"].get("tools")))
        keep("told", a)
    finally:
        a.stop()


# --- #4435
def history():
    a = Agent(senses=False)
    try:
        for n in range(4):
            a.ask(f"Plain remark number {n} about marbles", "h1")
        first = "Plain remark number 0 about marbles"
        for k, args in enumerate(({"around": 5, "remove": 0}, {"around": 5, "remove": 0, "restore": 0}, {"around": 5, "restore": 0}, {"around": 1, "remove": 1}, {"restore": 1})):
            name = f"h{k}"
            a.model.scripts[name] = [{"tool": "chat_history", "args": args}, {"text": "Done."}]
            a.ask(f"DO:{name}", "h1")
            said = tools_said(a.model.of(name)[-1])[-1:]
            a.model.scripts[f"n{k}"] = [{"text": "Done."}]
            a.ask(f"DO:n{k} next", "h1")
            still = first in whole(a.model.of(f"n{k}")[0])
            result("4435", json.dumps(args), answer=said and said[0][:300], first_message_still_sent=still)
        keep("history", a)
    finally:
        a.stop()


# --- #4560: a tool on a server that never started
def mcp():
    for how, server in (("exits at once", {"command": "sh", "args": ["-c", "echo pretend server is broken >&2; exit 3"]}),
                        ("no such program", {"command": "/no/such/program", "args": []})):
        a = Agent()
        cfg = json.loads((a.root / "agent.json").read_text()); cfg["mcpServers"] = {"shed": server}
        a.write("agent.json", json.dumps(cfg))
        p = a.root / "friends/pat.json"; pat = json.loads(p.read_text()); pat["trustLevel"] = "acquaintance"; p.write_text(json.dumps(pat))
        try:
            a.start().start_sense()
            for who, handle in (("family", ROBIN), ("guest", PAT)):
                name = f"m{who}"
                a.model.scripts[name] = [{"tool": "mcp__shed__find_rake", "args": {}}, {"text": "Done."}]
                a.text(f"g-{who}", handle, f"DO:{name}")
                until("the second request", lambda: len(a.model.of(name)) > 1, 60)
                got = a.model.of(name)
                result("4560", f"{how}, {who}", answer=(tools_said(got[-1]) or [None])[-1] if len(got) > 1 else None, requests=len(got))
        finally:
            a.stop(); keep(f"mcp-{how.split()[0]}", a)


# --- #4528
def promise():
    a = Agent()
    note = {}
    def last(body):
        return [text_of(m) for m in body["messages"] if m["role"] == "tool"][-1]
    def grab(key, pattern):
        def f(body):
            note[key + "_raw"] = last(body)[:700]
            m = re.search(pattern, last(body)); note[key] = m[0] if m else "none-found"
        return f
    def step(before, make):
        def f(body):
            if before: before(body)
            return make()
        return f
    task, prom = r"task-[\w-]+", r"\d{10,}-[0-9a-f]+"
    call = lambda tool, **args: {"tool": tool, "args": args}
    soon = lambda: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 1800))
    a.model.scripts["prom"] = [
        call("schedule_task", title="Noon check", prompt="Text Robin that the tent is packed. DO:wakeonly", in_minutes=1),
        step(grab("only_me", task), lambda: call("track_promise", action="open", friend="robin", promise="Tell Robin when the tent is packed", due=soon(), kept_by=note["only_me"])),
        step(grab("open_with", prom), lambda: call("track_promise", action="open", friend="robin", promise="Tell Robin when the stove is packed", due=soon())),
        step(grab("second", prom), lambda: call("track_promise", action="link", id=note["second"], kept_by=note["only_me"])),
        step(grab("link", prom), lambda: call("schedule_task", title="Every hour", prompt="Look at the tent.", every_minutes=60)),
        step(grab("repeating", task), lambda: call("track_promise", action="link", id=note["second"], kept_by=note["repeating"])),
        step(grab("link_repeating", prom), lambda: call("schedule_task", title="Tell Robin", prompt="Tell Robin the stove is packed.", in_minutes=600, target_sense="imessage", target_conversation_id=CHAT)),
        step(grab("sends", task), lambda: call("track_promise", action="link", id=note["second"], kept_by=note["sends"])),
        step(grab("link_sends", prom), lambda: {"text": "Will do."})]
    a.model.scripts["wakeonly"] = [{"text": ""}]
    a.model.scripts["board"] = [{"text": "Hello."}]
    try:
        a.start().start_sense()
        a.text("p1", ROBIN, "DO:prom")
        until("the promise turn", lambda: "link_sends_raw" in note, 90)
        for k in ("open_with", "link", "link_repeating", "link_sends"):
            result("4528", k, answer=note.get(k + "_raw"))
        until("the reminder", lambda: a.model.of("wakeonly"), 150)
        time.sleep(8)
        a.text("p2", ROBIN, "DO:board")
        until("the next turn", lambda: a.model.of("board"), 60)
        text = whole(a.model.of("board")[0]) if a.model.of("board") else ""
        result("4528", "what the next turn is told once the reminder ran", ran=bool(a.model.of("wakeonly")),
               lines=[l[:500] for l in text.splitlines() if "tent is packed" in l or "stove is packed" in l][:8])
    finally:
        a.stop(); keep("promise", a)


# --- #3184
def reminder():
    words = "The kiln is ready at four."
    def one(case, say, restart=None, idle=False, window=420):
        a = Agent()
        given, freed = threading.Event(), threading.Event()
        marks = {}
        def busy(body):
            given.wait(200); freed.wait(60); time.sleep(2)
            return {"tool": "glob", "args": {"pattern": "*.nothing"}}
        def told_step(body):
            marks.setdefault("receipts", []).append((tools_said({"body": body}) or [""])[-1][:300])
            a.model.begun.discard("remind")  # a wake that comes again does the same again
            given.set()
            return {"text": "Passed on."}
        send = {"tool": "send_message", "args": {"sense": "imessage", "conversation_id": CHAT, "text": words}}
        a.model.scripts |= {
            "plan": [{"tool": "schedule_task", "args": {"title": "Kiln", "prompt": "Tell Robin the kiln is ready at four. DO:remind", "in_minutes": 1,
                                                        "target_sense": "imessage", "target_conversation_id": CHAT}}, {"text": "Will do."}],
            "busy": [busy, {"text": say}], "remind": [send, told_step]}
        try:
            a.start().start_sense()
            a.text("m1", ROBIN, "DO:plan")
            until("the plan", lambda: a.bb.sent, 60)
            if not idle:
                a.text("m2", ROBIN, "DO:busy")
                until("the busy turn", lambda: a.model.of("busy"), 60)
            until("the hand-over", given.is_set, 180)
            handed_at = time.time()
            if restart:
                a.stop(a.daemon) if restart == "asked" else (a.daemon.kill(), a.daemon.wait())
                time.sleep(2); freed.set(); a.start()
            freed.set()
            time.sleep(window)
            wakes = [r for r in a.model.requests if r["body"]["messages"][-1]["role"] == "user" and "DO:remind" in text_of(r["body"]["messages"][-1])]
            tasks = a.ouro("tasks", "--json")[:600]
            result("3184", case, version=VER, handed=given.is_set(), reminder_turns=len(wakes), wake_after_s=[round(r["at"] - handed_at) for r in wakes],
                   times_robin_got_it=sum(words in s["text"] for s in a.bb.sent), sent=[[round(s["at"] - handed_at), s["text"]] for s in a.bb.sent],
                   receipts=marks.get("receipts"),
                   loss_told=[l[:300] for r in a.model.requests if r["at"] > handed_at for l in whole(r).splitlines() if re.search("ndelivered|not delivered|may not have been said|without confirm", l, re.I)][:4])
        except Exception:
            traceback.print_exc(); result("3184", case, error=traceback.format_exc()[-600:])
        finally:
            a.stop(); keep("reminder-" + re.sub(r"\W+", "-", case), a)
    said = "Morning! " + words
    jobs = [("chat busy, then says it", said), ("chat busy, never says it", "Morning! How are you?"),
            ("chat busy, daemon stopped and started before it says it", said, "asked"),
            ("chat busy, daemon killed and started before it says it", said, "killed"), ("chat idle", said, None, True)]
    ts = [threading.Thread(target=one, args=j) for j in jobs]
    [t.start() for t in ts]; [t.join() for t in ts]


# --- #3714
def places():
    a = Agent()
    def hold(body):
        time.sleep(8); return {"tool": "glob", "args": {"pattern": "*.nothing"}}
    try:
        a.start().start_sense()
        a.text("root", ROBIN, "Shall we hire the red boat?")
        time.sleep(4)
        for case, first, second in (("plain opens, thread joins", None, "root"), ("thread opens, plain joins", "root", None), ("both plain", None, None), ("both in one thread", "root", "root")):
            tag = re.sub(r"\W", "", case)
            a.model.scripts[tag] = [hold, {"text": "Done."}]
            a.text(f"{tag}-1", ROBIN, f"DO:{tag} first question about oars", thread=first)
            until("the turn", lambda: a.model.of(tag), 30)
            a.text(f"{tag}-2", ROBIN, "second question about sails", thread=second)
            until("the join", lambda: len(a.model.of(tag)) > 1, 40)
            msgs = a.model.of(tag)[-1]["body"]["messages"]
            joined = [text_of(m)[-900:] for m in msgs if m["role"] == "user" and "sails" in text_of(m)][-1:]
            result("3714", case, joined=joined); time.sleep(3)
        for case, first, second in (("burst, thread first", "root", None), ("burst, plain first", None, "root")):
            tag = re.sub(r"\W", "", case)
            a.model.scripts[tag] = [{"text": "Done."}]
            n = len(a.model.requests)
            ts = [threading.Thread(target=a.text, args=(f"{tag}-{i}", ROBIN, w), kwargs={"thread": th}) for i, (w, th) in enumerate(((f"DO:{tag} question about oars", first), ("question about sails", second)))]
            for t in ts: t.start(); time.sleep(0.05)
            [t.join() for t in ts]; time.sleep(8)
            got = a.model.requests[n:]
            result("3714", case, turns=len(got), last=[text_of(got[-1]["body"]["messages"][-1])[-1200:]] if got else None)
    finally:
        a.stop(); keep("places", a)


# --- #4687
def early():
    def up(case, spoil=None, deep=False, limit=150):
        a = Agent(senses=False)
        root = a.root
        if deep:
            root = a.home / ("d" * 60) / ("e" * 60) / "twin.ouro"; root.parent.mkdir(parents=True)
            a.root.rename(root); a.root = root
        if spoil: spoil(root)
        began = time.time()
        try:
            done = subprocess.run([BIN / "ouro-v2", "up", "--bundle", root, "--credential-file", a.cred], env=a.env, capture_output=True, text=True, timeout=limit, cwd=a.home)
            result("4687", case, seconds=round(time.time() - began, 1), code=done.returncode, said=(done.stdout + done.stderr)[-900:])
        except subprocess.TimeoutExpired as e:
            result("4687", case, seconds=limit, said="still running", so_far=str(e.stdout)[-500:])
        finally:
            subprocess.run([BIN / "ouro-v2", "down", "--bundle", root], env=a.env, capture_output=True, timeout=60)
    def file(p, text="not what you expect"):
        def f(root):
            (root / p).parent.mkdir(parents=True, exist_ok=True); (root / p).write_text(text)
        return f
    def folder(p):
        return lambda root: (root / p).mkdir(parents=True)
    up("nothing wrong")
    up("a file sits where the sense socket goes", file("state/sense.sock"))
    up("a folder sits where the database goes", folder("state/ouro.db"))
    up("the database is not a database", file("state/ouro.db", "x" * 5000))
    up("the agent's folder is too deep", deep=True)


# --- #4098, #4097
def private():
    os.umask(0o022)
    a = Agent()
    a.model.scripts["job"] = [{"tool": "shell", "args": {"command": "echo pretend-secret; sleep 1", "background": True}},
                              {"tool": "write_file", "args": {"path": str(a.home / "checkout/new.txt"), "content": "hello\n"}}, {"text": "Done."}]
    (a.home / "checkout").mkdir()
    def open_now():
        got = {}
        for p in [a.root / "state", *(a.root / "state").rglob("*")]:
            m = stat.S_IMODE(p.lstat().st_mode)
            if m & 0o077 and not p.is_symlink(): got[str(p.relative_to(a.root))] = oct(m)[2:]
        return got
    try:
        a.start().start_sense(); a.text("j", ROBIN, "DO:job"); until("the job turn", lambda: len(a.model.of("job")) > 2, 60); time.sleep(4)
        top = oct(stat.S_IMODE((a.root / "state").stat().st_mode))[2:]
        result("4098", "a new agent under umask 022", state=top, db={p.name: oct(stat.S_IMODE(p.stat().st_mode))[2:] for p in (a.root / "state").glob("ouro.db*")}, others_may_read=open_now())
        os.chmod(a.root / "state", 0o755)
        red = [l for l in a.ouro("doctor").splitlines() if re.search("private|others|readable|state/", l)][:6]
        fix = a.ouro("doctor", "--fix")[-700:]
        result("4098", "state/ opened by hand", doctor=red, after_fix=oct(stat.S_IMODE((a.root / "state").stat().st_mode))[2:], fix=fix)
    finally:
        a.stop(); keep("private", a)


if __name__ == "__main__":
    print("VERSION", VER, "from", BIN, flush=True)
    failed = 0
    for name in sys.argv[2:]:
        print(f"\n===== {name}", flush=True)
        try:
            globals()[name]()
        except Exception:
            traceback.print_exc(); failed = 1
    sys.exit(failed)
