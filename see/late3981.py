"""#3981: a daemon killed in a turn that answered two questions and then read a third. Made-up people, a stand-in
model and a stand-in BlueBubbles, with the published friends, which is down until the daemon is back."""
import signal

from lib import *

FRIENDS = pathlib.Path.home() / "friends/node_modules/@ouro.bot/friends/dist/mcp/bin.js"
CHAT = f"iMessage;-;{ROBIN}"
ANSWER = "The boiler is on, and the bins went out."
FIRST, SECOND, THIRD = "Is the boiler on?", "Did the bins go out?", "And who is feeding the cat?"


def ask_friends(a, calls):
    """Asks a friends of its own, over the same folder, once the daemon is gone."""
    lines = [{"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "trial", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"}]
    lines += [{"jsonrpc": "2.0", "id": n + 1, "method": "tools/call", "params": {"name": t, "arguments": args}}
              for n, (t, args) in enumerate(calls)]
    p = subprocess.Popen(["node", str(FRIENDS), "--dir", str(a.root / "friends")], env=a.env, stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    got = {}
    for line in lines:
        p.stdin.write(json.dumps(line) + "\n")
        p.stdin.flush()
        if "id" in line:
            for back in p.stdout:
                m = json.loads(back)
                if m.get("id") == line["id"] and "method" not in m:
                    got[m["id"]] = m
                    break
    p.kill()
    return [got.get(n + 1) for n in range(len(calls))]


def records(a):
    found = []
    for f in sorted((a.root / "friends/_rooms").glob("*.jsonl")):
        for line in f.read_text().splitlines():
            try:
                found.append(json.loads(line.strip().strip(",")))
            except ValueError:
                pass
    return found


def trial(case, third):
    up = pathlib.Path(tempfile.mkdtemp(prefix="friends-", dir="/tmp")) / "up"
    # The daemon reads the friends version from this command, so it's the one a real agent has. Only `npx` is ours.
    a = Agent(friends=os.environ["FRIENDS_VERSION"])
    npx = up.parent / "npx"
    npx.write_text(f'#!/bin/sh\n[ -e {up} ] || exit 1\nshift 2\nexec node {FRIENDS} "$@"\n')
    npx.chmod(0o755)
    a.env["PATH"] = f"{up.parent}:" + a.env["PATH"]
    began, second, last, stuck, ending = (threading.Event() for _ in range(5))
    back = {"up": False}
    glob = lambda n: {"tool": "glob", "args": {"pattern": f"*.nothing{n}"}}

    def opens(body):
        began.set()
        second.wait(60)
        return glob(1)

    def after_answer(body):
        last.wait(60)
        return glob(2)

    def cut(body):
        if back["up"]:
            ending.wait(60)
            return {"text": "NO_REPLY"}
        stuck.set()
        time.sleep(90)
        return {"text": "NO_REPLY"}

    a.model.scripts["turn"] = [
        opens, {"tool": "send_message", "args": {"sense": "imessage", "conversation_id": CHAT, "text": ANSWER}},
        after_answer, glob(3), cut] + [{"text": "NO_REPLY"}] * 6
    real = a.model.reply

    def quiet(body):
        said = real(body)
        return {"text": "NO_REPLY"} if said.get("text", "").startswith("Noted.") else said

    a.model.reply = quiet
    try:
        a.start().start_sense()
        until("the first text", lambda: a.text("m1", ROBIN, f"{FIRST} DO:turn")[0][0] == 200)
        until("the turn", began.is_set)
        log(case, "second:", a.text("m2", ROBIN, SECOND))
        time.sleep(1)
        written = time.time()
        second.set()
        until("the answer", lambda: any(s["text"] == ANSWER for s in a.bb.sent))
        time.sleep(1)
        if third:
            log(case, "third:", a.text("m3", ROBIN, THIRD, sent_at=written))
            time.sleep(1)
        last.set()
        until("the turn to be cut off in", stuck.is_set)
        read_third = [r["step"] for r in a.model.of("turn") if THIRD in json.dumps(r["body"])]
        time.sleep(1)
        heard_before = [r for r in records(a) if "text" in r]
        a.daemon.send_signal(signal.SIGKILL)
        a.daemon.wait()
        a.stop(a.sense)
        back["up"] = True
        up.write_text("")
        again = time.time()
        a.start().start_sense()
        went_on = until("the turn to go on", lambda: [r for r in a.model.of("turn") if r["at"] > again], 60)
        # Ending the turn quietly settles all it read, so friends is asked while it still runs.
        until("friends to hear of the answer", lambda: any(r.get("messageId") == "out-0" for r in records(a)), 45)
        time.sleep(5)
        kept = records(a)
        heads = {v for r in kept for v in (r.get("id"), r.get("room")) if isinstance(v, str) and "imessage" in v.lower()}
        seen = {}
        for room in sorted(heads | {CHAT, f"imessage:{CHAT}"}):
            got = ask_friends(a, [("perceive", {"room": room, "self": "twin"})])[0]
            words = got["result"]["content"][0]["text"] if got and "result" in got else json.dumps(got)
            try:
                said = json.loads(words)
            except ValueError:
                said = {"text": words}
            if said.get("status") != "not_found":
                now = said.get("now") or said
                seen[room] = {"owed": now.get("owed") if isinstance(now, dict) else None, "says": words[:2500]}
        order = [r.get("messageId") for r in sorted((r for r in kept if r.get("type") == "message"), key=lambda r: r.get("told") or r["at"])]
        owed = [o.get("quote") for v in seen.values() for o in v["owed"] or []]
        replied_to = [r.get("replyTo") for r in kept if r.get("messageId") == "out-0"]
        ending.set()
        time.sleep(5)
        a.stop()
        result("3981", case, order_told=order, answer_told_as_reply_to=replied_to, still_owed=owed, third_question_read_at_steps=read_third, friends_heard_before_the_restart=len(heard_before),
               turn_went_on=bool(went_on), sent=[s["text"] for s in a.bb.sent],
               friends_was_told=[r for r in kept][:12], friends_says=seen)
    finally:
        a.stop()
        a.tail(12)


if __name__ == "__main__":
    run_all({"read-late": lambda: trial("a third question, read after the answer", True),
             "answered": lambda: trial("both questions read before the answer (control)", False)})
