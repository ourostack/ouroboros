"""Tries the parts of #3882 the crash trial left out, on a published release, with made-up chats."""
import json
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import unquote, urlsplit

sys.path.insert(0, str(Path(__file__).parent.parent / "engine/tools/lived-in"))
import run_lived_in as li

ctx = li.Context(Path(sys.argv[1]).resolve())
begin = time.monotonic()
output = threading.Lock()
SLOW_S = 4


def note(case, **values):
    with output:
        print(json.dumps(dict(case=case, at=round(time.monotonic() - begin, 1), **values)), flush=True)


def ask(w, tag, name, args):
    prompt = "Run check " + tag
    w.model.add_rule(tag, li.when_user_ends_with(prompt), li.Reply(tool_name=name, tool_args=args))
    started = time.monotonic()
    w.control("POST", f"/v1/conversations/{tag}/messages", {"message": prompt, "trust": "family"}, timeout=75)
    calls = w.model.requests_where(lambda r: r.final_role() == "tool" and any(prompt in t for t in r.all_texts()))
    return (calls[-1].final_text() if calls else ""), round(time.monotonic() - started, 1)


def phone(w, words, lose):
    """Puts sends on the phone; with `lose`, drops BlueBubbles' answer to `words` and never finds them."""
    answer, handle = w.bb._answer, w.bb.handle
    lookups, slow = [], threading.Event()

    def receive(h, call, status, data, outcome=None):
        if lose and call["path"] == "/api/v1/message/text" and status == 200 and data["data"].get("text") == words:
            h.close_connection = True
            h.connection.shutdown(2)
            return None
        return answer(h, call, status, data, outcome)

    def route(h, method):
        path = unquote(urlsplit(h.path).path)
        if lose and ((method == "GET" and (path.startswith("/api/v1/message/") or path.endswith("/message")
                                           or path.endswith("/messages"))) or path == "/api/v1/message/query"):
            lookups.append(path)
            if method == "POST":
                li.read_request_body(h)
            if slow.is_set():
                time.sleep(SLOW_S)
            if path.startswith("/api/v1/message/") and not path.endswith("/query"):
                return h.send_json(404, {"status": 404, "data": None})
            return h.send_json(200, {"status": 200, "data": [], "metadata": {"total": 0}})
        return handle(h, method)

    w.bb._answer, w.bb.handle = receive, route
    return lookups, slow


def recheck(tag):
    words = f"The {tag} parcel is at the blue gate."
    with li.World(tag, ctx) as w:
        w.set_agent_setting("autoUpdate", False)
        lookups, slow = phone(w, words, True)
        w.start()
        said, _ = ask(w, tag + "-send", "send_message",
                      {"sense": "imessage", "conversation_id": li.CHAT_GUID, "text": words})
        sent = time.monotonic()
        note(tag + "-send", told=said[:300], in_chat=len(w.bb.agent_bubbles_with(words)))
        slow.set()

        def look(stage):
            before = len(lookups)
            said, seconds = ask(w, f"{tag}-{stage}", "peek_session", {"session": li.IMESSAGE_SESSION})
            note(f"{tag}-{stage}", after_send_s=round(time.monotonic() - sent), new_lookups=len(lookups) - before,
                 seconds=seconds, shown_unconfirmed='"kind":"unconfirmed"' in said and words in said)

        look("early1")
        look("early2")
        before = len(lookups)
        time.sleep(20)
        note(tag + "-idle", new_lookups=len(lookups) - before)
        time.sleep(max(0, 570 - (time.monotonic() - sent)))
        look("before-ten")
        time.sleep(max(0, 625 - (time.monotonic() - sent)))
        look("late1")
        look("late2")
        question = "Was there a parcel for me? " + tag
        before, started = len(lookups), time.monotonic()
        w.deliver(tag + "-q", question)
        li.wait_until(lambda: w.model.asked(question), 40)
        reqs = w.model.asked(question)
        text = "\n".join(reqs[0].all_texts()) if reqs else ""
        note(tag + "-next-turn", asked=len(reqs), new_lookups=len(lookups) - before,
             seconds_to_model=round(time.monotonic() - started, 1), warned="delivery unconfirmed" in text and words in text)
        note(tag + "-end", in_chat=len(w.bb.agent_bubbles_with(words)))


def echo(tag, lose, crash):
    """The turn sends `words` with its tool, then ends by saying them. `crash` kills the daemon in between."""
    words = f"Your {tag} parcel came at noon."
    question = f"Did the {tag} parcel come?"
    with li.World(tag, ctx) as w:
        w.set_agent_setting("autoUpdate", False)
        phone(w, words, lose)
        w.start()
        hold = threading.Event()

        def ours(r):
            return any(question in t for t in r.all_texts())

        def called(r):
            return any(m.get("role") == "tool" for m in r.messages)

        w.model.add_rule(tag + "-tool", lambda r: ours(r) and not called(r),
                         li.Reply(tool_name="send_message", tool_args={
                             "sense": "imessage", "conversation_id": li.CHAT_GUID, "text": words}))
        w.model.add_rule(tag + "-last-words", ours, li.Reply(text=words, hold=hold if crash else None, hold_s=60))
        w.deliver(tag + "-q", question)
        after = lambda: w.model.requests_where(lambda r: ours(r) and called(r))
        if not li.wait_until(after, 40):
            raise RuntimeError("the turn never got past its tool call")
        note(tag + "-sent", told=after()[0].final_text()[:300], in_chat=len(w.bb.agent_bubbles_with(words)))
        if crash:
            w.daemon.kill()
            w.daemon.wait()
            seen = len(w.model.requests)
            hold.set()
            w.restart()
        settled = w.wait_turn_settled(li.imessage_turn_key(tag + "-q"), 60)
        time.sleep(5)
        note(tag + "-end", settled=settled, status=w.turn_status(li.imessage_turn_key(tag + "-q")),
             asked_after_restart=len([r for r in w.model.requests[seen:] if ours(r)]) if crash else None,
             in_chat=len(w.bb.agent_bubbles_with(words)),
             all_bubbles=[b.text[:80] for b in w.bb.snapshot_bubbles() if b.sender == "agent"])


note("start", version=subprocess.check_output([ctx.bin_dir / "ouro-v2", "--version"], text=True).strip())
with tempfile.TemporaryDirectory(prefix="trial-desk-") as tmp:
    why = li.fetch_desk(ctx, Path(tmp))
    if why:
        raise RuntimeError(why)
    jobs = {t: (lambda t=t: recheck(t)) for t in ("recheck", "recheck2")}
    for n in ("", "2", "3"):
        jobs["plain" + n] = lambda t="plain" + n: echo(t, False, True)
        jobs["lost" + n] = lambda t="lost" + n: echo(t, True, True)
    jobs["nocrash"] = lambda: echo("nocrash", True, False)
    failed = []
    with ThreadPoolExecutor(4) as pool:
        for tag, job in [(t, pool.submit(j)) for t, j in jobs.items()]:
            try:
                job.result()
            except Exception as exc:
                failed.append(tag)
                note(tag + "-error", kind=type(exc).__name__, detail=str(exc)[:400])
note("finish", failed=failed)
sys.exit(1 if failed else 0)
