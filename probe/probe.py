"""Tries four released fixes from outside, for ourostack/ouroboros#4264. Never merged.

It drives the release under test with the lived-in gate's fake phone, fake Teams and scripted
model, in a throwaway bundle, and writes down what each person saw and what the model was told.

Ways to hit each fault, listed before running:

handoff (#3831): a line handed to a chat's running turn, where that turn
  says it in the exact words / its own words / with different digits, before a tool call, then rests;
  says it and then finishes with other words; never says it; says it but delivery is unconfirmed;
  never reads it because the turn ends first; fails at the model and is retried;
  is killed with the daemon, on the same machine and moved to another; Teams as well as iMessage;
  a wake-up in a chat at friend trust, which may not see the person's chat.
names (#3883): another session's name, which holds a phone number, reaching a guest's model by
  send_message while idle, send_message into a running turn, steer_session while idle, and
  steer_session into a running turn. A family chat still gets the name.
heartbeat (#3846): a card's wait on another build's test, a release, a test run (not waits on the
  number); real waits; a bare number with two repositories, open or missing in one of them.
jobs (#3798): time of one-off commands with 0 and 50 jobs, the daemon up and down; and a restart
  still finding jobs that ended, kept running, died, or whose pid is now another process.
"""

import argparse
import copy
import json
import os
import re
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "engine" / "tools" / "lived-in"))
import run_lived_in as li  # noqa: E402
from run_lived_in import Reply, World, message_text, wait_until  # noqa: E402

GUEST = "+12025550177"
GUEST_CHAT = f"iMessage;-;{GUEST}"
GUEST_SESSION = f"imessage:{GUEST_CHAT}"
NUMBER = "2025550143"
OUT = Path(".")
OLD = None
WAKE = "gave the turn running in"
CONTEXT = re.compile(r"<turn_context.*?(</turn_context>|\Z)", re.S)


def plain(text):
    """A message without the harness's own block, which quotes other sessions."""
    return CONTEXT.sub("", text)


def mine(req):
    """What this session was told, without the harness's own blocks."""
    return [plain(t) for t in req.all_texts()]


def beside(req):
    return any("You are answering beside yourself" in t for t in req.all_texts())


class Script:
    """The model: `ASK <case>` plays that case's replies in order, `DO <tool> <json>` calls the
    tool once, anything else is answered in a word. A turn past its script rests."""

    def __init__(self, world):
        self.w = world
        self.asks = {}
        self.wakes = []
        self.on_wake = []
        self.log = []
        world.model._pick = self.pick

    def pick(self, req):
        reply = self.choose(req)
        self.log.append({"seq": req.seq, "last": req.final_role(),
                         "text": req.all_texts()[-1][-1500:] if req.messages else "",
                         "reply": reply.tool_name or reply.text[:80]})
        return reply

    def rest(self, req):
        names = [((t.get("function") or {}).get("name")) for t in req.body.get("tools") or []]
        if "rest" in names:
            return Reply(tool_name="rest", tool_args={"reason": "nothing to add"})
        return Reply(text="Done.")

    def choose(self, req):
        if beside(req):
            return self.rest(req)
        msgs = req.messages
        for i in range(len(msgs) - 1, -1, -1):
            if msgs[i].get("role") != "user":
                continue
            text = plain(message_text(msgs[i]))
            if text.lstrip().startswith("[harness: now]"):
                continue
            step = sum(1 for m in msgs[i + 1:] if m.get("role") == "assistant")
            if WAKE in text or "in-doubt" in text:
                if step == 0:
                    self.wakes.append({"prompt": text, "at": time.monotonic(),
                                       "all": "\n".join(req.all_texts())})
                    if self.on_wake:
                        return self.on_wake.pop(0)
                return self.rest(req)
            do = re.search(r"DO (\w+) (\{.*\})", text, re.S)
            if do:
                if step == 0:
                    return Reply(tool_name=do[1], tool_args=json.loads(do[2]))
                return Reply(text="Done.")
            ask = re.findall(r"ASK (\w+)", text)
            if ask and ask[-1] in self.asks:
                replies = self.asks[ask[-1]]
                reply = replies[step] if step < len(replies) else self.rest(req)
                if reply.status == 400:  # fails once; the turn that tries again only rests
                    self.asks[ask[-1]] = []
                return reply
            if "SAY " in text:
                return Reply(text="Hello back.") if step == 0 else self.rest(req)
            if "[Habit:" in text:
                return Reply(text="Nothing to report.")
        return Reply(text="Noted.")

    def saw(self, name):
        return self.w.model.requests_where(
            lambda r: not beside(r) and any(
                re.search(rf"ASK {name}\b", t) and " DO " not in t for t in mine(r)))


def tool(name, _text="", _hold=None, **args):
    return Reply(text=_text, tool_name=name, tool_args=args, hold=_hold, hold_s=60)


def busy(hold=None, text="", tag="x"):
    return tool("shell", text, hold, command=f"echo step-{tag}")


def tool_results(w, conversation):
    """What `DO` tools answered in the session `conversation`."""
    out = []
    for r in w.model.requests_where(lambda r: r.final_role() == "tool"):
        if any(f"[{conversation}]" in t for t in mine(r)):
            out.append(r.final_text()[:900])
    return out


def do(w, conversation, name, args, trust="family"):
    status, body = w.control("POST", f"/v1/conversations/{conversation}/messages", {
        "message": f"[{conversation}] DO {name} {json.dumps(args)}", "trust": trust}, timeout=60)
    got = tool_results(w, conversation)
    return {"status": status, "tool": got[-1] if got else str(body)[:400]}


def quiet(w, still=6.0, limit=60.0):
    """Waits until the model has had no request for `still` seconds."""
    end = time.monotonic() + limit
    count, since = -1, time.monotonic()
    while time.monotonic() < end:
        now = len(w.model.requests)
        if now != count:
            count, since = now, time.monotonic()
        elif time.monotonic() - since > still:
            return True
        time.sleep(0.25)
    return False


def new_lines(w, before):
    """Lines of the next turn in Alex's chat that no earlier request held."""
    out = []
    for r in w.model.requests_where(lambda r: any("SAY anything new" in t for t in mine(r))):
        for t in r.all_texts():
            out += [x[:900] for x in t.splitlines() if x not in before and x[:900] not in out]
    return out


def seen_by_alex(w, teams=False):
    if teams:
        return [t for who, t, _ in w.teams.on_screen() if who == "agent"]
    return [b.text for b in w.bb.snapshot_bubbles() if b.sender == "agent"]


def side_effects(w):
    try:
        cols = [c[1] for c in w.db_rows("PRAGMA table_info(side_effect_journal)")]
        return [dict(zip(cols, map(str, row))) for row in
                w.db_rows("SELECT * FROM side_effect_journal")]
    except Exception as err:  # noqa: BLE001 - evidence only
        return [str(err)]


def drop_teams(w, fragment, refuse=False):
    """Teams shows an activity holding `fragment`, but its answer never comes back; or, with
    `refuse`, answers 403 and shows nothing."""
    real, kind = w.teams._take, w.teams.handle

    def handle(h, method):
        send = h.send_json

        def answer(code, body, *rest):
            if w.teams.calls and fragment in str(w.teams.calls[-1]["body"].get("text", "")) \
                    and code == 201 and not refuse:
                h.close_connection = True
                h.connection.shutdown(2)
                return None
            return send(code, body, *rest)
        h.send_json = answer
        kind(h, method)

    def take(activity, new_id):
        if refuse and fragment in str(activity.get("text", "")):
            raise ValueError("refused by the probe")
        return real(activity, new_id)
    w.teams._take, w.teams.handle = take, handle


def drop_responses(w, fragment):
    """BlueBubbles sends a text holding `fragment`, but its answer never comes back."""
    real = w.bb._send_text

    def send(h, call, payload):
        if fragment in str(payload.get("message", "")):
            w.bb._add_agent_bubble(str(payload["message"]), "text",
                                   str(payload.get("tempGuid", "")), None)
            call["outcome"] = "sent, answer dropped"
            h.close_connection = True
            h.connection.shutdown(2)
            return
        real(h, call, payload)
    w.bb._send_text = send


# ---------------------------------------------------------------------------------------------
# #3831: a line handed to a running turn
# ---------------------------------------------------------------------------------------------

LINE = "Heads up, your train leaves at nine from platform four tonight."
OWN = "By the way, tonight's train goes at nine and it is on platform four."


def handoff(ctx, name, after, teams=False, drop=None, refuse=None, trust="family",
            kill=None, moved=False, on_wake=None, release_after=0.0):
    """Alex's turn is held mid-work, a second session sends LINE to that chat, the turn goes on
    with `after`. Returns what Alex saw and any wake-up the sender got."""
    with World(name, ctx, extra_senses=("teams",) if teams else ()) as w:
        s = Script(w)
        s.on_wake = list(on_wake or [])
        held = threading.Event()
        first = busy(held, tag="one")
        s.asks[name] = [first] + after
        w.start()
        if teams:
            w.start_teams_sense()
        if drop:
            (drop_teams if teams else drop_responses)(w, drop)
        if refuse:
            drop_teams(w, refuse, True)
        try:
            text = f"Please look into it. ASK {name}"
            if teams:
                w.deliver_teams("t-1", text)
            else:
                w.deliver("m-1", text)
            if not wait_until(lambda: s.saw(name), 30):
                return {"error": "the turn never started"}
            sent = do(w, f"errand-{name}", "send_message", {
                "sense": "teams" if teams else "imessage",
                "conversation_id": li.TEAMS_CHAT if teams else li.CHAT_GUID,
                "text": LINE}, trust)
            if kill == "unread":
                w.daemon.send_signal(signal.SIGKILL)
                w.daemon.wait()
                held.set()
            else:
                held.set()
            if kill == "read":
                # The turn has been given the line (its next request is held); then it is killed.
                wait_until(lambda: len(s.saw(name)) >= 2, 30)
                w.daemon.send_signal(signal.SIGKILL)
                w.daemon.wait()
            if kill:
                s.asks[name] = [Reply(text="Back again, nothing new.")]
                if moved:
                    path = w.home / ".ouro-cli" / "machine.json"
                    was = path.read_text() if path.exists() else None
                    path.parent.mkdir(exist_ok=True)
                    path.write_text(json.dumps({"schemaVersion": 1, "machineId": "machine_moved",
                                                "hostnameAliases": ["moved"]}))
                    sent["machine_was"] = was
                li._terminate(w.sense, 5)
                if teams:
                    li._terminate(w.teams_sense, 5)
                w.start()
                if teams:
                    w.start_teams_sense()
            quiet(w, 12 if kill else 6, 90)
            # A line in doubt comes back to its sender after about half a minute.
            wait_until(lambda: s.wakes, 40)
            quiet(w, 5, 40)
            saw = seen_by_alex(w, teams)
            told = any(LINE in t for r in s.saw(name) for t in mine(r))
            before = {x for r in w.model.requests for t in r.all_texts() for x in t.splitlines()}
            w.deliver_teams("t-9", "SAY anything new") if teams else \
                w.deliver("m-9", "SAY anything new")
            quiet(w, 5, 40)
            result = {
                "sender_told": sent, "turn_read_the_line": told, "alex_saw": saw,
                "copies": sum(1 for t in saw if "train" in t),
                "copies_later": sum(1 for t in seen_by_alex(w, teams) if "train" in t),
                "next_turn_told": [x for x in new_lines(w, before) if "train" in x
                                   or "lost" in x or "again" in x][:8],
                "wakes": len(s.wakes), "wake_prompts": [x["prompt"] for x in s.wakes],
                "journal": side_effects(w),
                "turns": [str(r) for r in w.db_rows(
                    "SELECT inbound_key, machine_id, status, last_error FROM turn_attempts")]
                if kill else [],
            }
            result["model"] = s.log
            return result
        finally:
            held.set()


def second_loss(ctx, name):
    """The line is lost, the wake-up sends it again into another running turn, which loses it
    again. Is the sender told, and does the line go out more than twice?"""
    with World(name, ctx) as w:
        s = Script(w)
        one, two = threading.Event(), threading.Event()
        s.asks["loss1"] = [busy(one, tag="one")]
        s.asks["loss2"] = [busy(two, tag="three")]
        w.start()
        drop_responses(w, LINE)
        again = LINE + " (sent again)"
        started = {}

        def wake():
            # Another turn is running in the chat by the time the woken session sends.
            w.deliver("m-2", "And this? ASK loss2")
            started["two"] = wait_until(lambda: s.saw("loss2"), 30)
            return tool("send_message", sense="imessage", conversation_id=li.CHAT_GUID, text=again)
        real = s.choose

        def choose(req):
            reply = real(req)
            if reply.tool_name == "send_message" and (reply.tool_args or {}).get("text") == "WAKE":
                return wake()
            return reply
        s.choose = choose
        s.on_wake = [tool("send_message", text="WAKE")]
        try:
            w.deliver("m-1", "Please look into it. ASK loss1")
            wait_until(lambda: s.saw("loss1"), 30)
            sent = do(w, f"errand-{name}", "send_message", {
                "sense": "imessage", "conversation_id": li.CHAT_GUID, "text": LINE})
            one.set()
            wait_until(lambda: "two" in started, 90)
            time.sleep(4)
            two.set()
            quiet(w, 6, 60)
            time.sleep(40)
            quiet(w, 5, 40)
            saw = seen_by_alex(w)
            before = {x for r in w.model.requests for t in r.all_texts() for x in t.splitlines()}
            w.deliver("m-9", "SAY anything new")
            quiet(w, 5, 40)
            return {"next_turn_told": [x for x in new_lines(w, before) if "train" in x
                                       or "lost" in x or "again" in x][:8],
                    "copies_later": sum(1 for t in seen_by_alex(w) if "train" in t),
                    "sender_told": sent, "second_turn_ran": started, "alex_saw": saw,
                    "copies": sum(1 for t in saw if "train" in t), "wakes": len(s.wakes),
                    "wake_prompts": [x["prompt"] for x in s.wakes], "journal": side_effects(w),
                    "model": s.log}
        finally:
            one.set()
            two.set()


def handoff_cases():
    own = [busy(None, OWN, "two")]
    digits = [busy(None, "By the way, your train is at 9 from platform 4 tonight.", "two")]
    exact = [busy(None, LINE, "two")]
    ends = [busy(None, OWN, "two"), Reply(text="And the garage is booked for Friday.")]
    never = [busy(None, "Still checking the garage, one moment please.", "two")]
    late = lambda: [Reply(text="late", hold=threading.Event(), hold_s=20)]  # noqa: E731
    t = {"teams": True}
    plan = {
        # said before a tool call
        "tmown": (own, t, 5), "tmdigits": (digits, t, 3), "tmexact": (exact, t, 1),
        "tmends": (ends, t, 2), "tmunsure": (own, {**t, "drop": OWN}, 3),
        "tmrefused": (own, {**t, "refuse": OWN}, 2), "tmretried": (own + [Reply(status=400, error={"error": {"message": "scripted"}})], t, 2),
        # not said there: it must still arrive
        "tmnever": (never, t, 2), "tmsilent": ([], t, 1), "tmfinal": ([Reply(text=OWN)], t, 1),
        # iMessage
        "own": (own, {}, 1), "silent": ([], {}, 1), "final": ([Reply(text=OWN)], {}, 1),
        # killed, on the same machine or moved
        "killread": (late, {"kill": "read"}, 1), "killunread": (own, {"kill": "unread"}, 1),
        "movedread": (late, {"kill": "read", "moved": True}, 2),
        "movedunread": (own, {"kill": "unread", "moved": True}, 3),
        # the wake-up, for a sender who may and may not read the chat
        "familywake": ([], {"drop": LINE}, 1), "friendwake": ([], {"drop": LINE, "trust": "friend"}, 2),
    }
    for n in ("killread", "killunread", "movedread", "movedunread"):
        after, how, _ = plan[n]
        plan["tm" + n] = (after, {**t, **how}, 3)
    plan["tmfriendwake"] = ([], {**t, "drop": LINE, "trust": "friend"}, 2)
    cases = {}
    for n, (after, how, times) in plan.items():
        for i in range(1, times + 1):
            tag = f"{n}{i}"
            cases[tag] = lambda c, tag=tag, after=after, how=how: handoff(
                c, tag, after() if callable(after) else list(after), **how)
    for i in (1, 2):
        cases[f"secondloss{i}"] = lambda c, i=i: second_loss(c, f"secondloss{i}")
    return cases


# ---------------------------------------------------------------------------------------------
# #3883: one person's number in another person's turn
# ---------------------------------------------------------------------------------------------


def guest_says(w, guid, text):
    data = li.friend_message(guid, text)
    data["handle"] = {"address": GUEST}
    data["chats"] = [{"guid": GUEST_CHAT, "participants": [{"address": GUEST}]}]
    return w.post_webhook({"type": "new-message", "data": data})


def add_guest(w, trust):
    path = w.bundle / "friends" / "friend-robin.json"
    path.write_text(json.dumps({
        "id": "friend-robin", "name": "Robin Guest", "trustLevel": trust,
        "externalIds": [{"provider": "imessage", "externalId": GUEST}]}))


def lines_with(requests, *needles):
    """Each distinct line holding one of `needles`, across `requests`."""
    found = []
    for r in requests:
        for t in r.all_texts():
            for line in t.splitlines():
                if any(n in line for n in needles) and line not in found:
                    found.append(line[:600])
    return found


def names(ctx, name, how, running, trust="friend"):
    text = "The table is booked for seven on Saturday, says the organiser."
    with World(name, ctx) as w:
        add_guest(w, trust)
        s = Script(w)
        held = threading.Event()
        s.asks["guest"] = [busy(held, tag="g"), Reply(text="All sorted.")]
        call = tool("send_message", sense="imessage", conversation_id=GUEST_CHAT, text=text) \
            if how == "send" else tool("steer_session", session=GUEST_SESSION, guidance=text)
        s.asks["owner"] = [call, Reply(text="Passed on.")]
        w.start()
        try:
            guest_says(w, "g-1", "SAY hello there")
            wait_until(lambda: any("SAY hello" in t for r in w.model.requests
                                   for t in r.all_texts()), 30)
            quiet(w, 3, 20)
            if running:
                guest_says(w, "g-2", "Any news? ASK guest")
                wait_until(lambda: s.saw("guest"), 30)
            w.deliver("a-1", "Pass it to Robin. ASK owner")
            wait_until(lambda: len(s.saw("owner")) >= 2, 30)
            held.set()
            quiet(w, 4, 40)
            guest_says(w, "g-3", "SAY thanks then")
            quiet(w, 4, 40)
            guests = w.model.requests_where(
                lambda r: any("SAY hello" in t or "ASK guest" in t for t in r.all_texts())
                and not any("ASK owner" in t for t in mine(r)))
            owner = [r.final_text()[:900] for r in s.saw("owner") if r.final_role() == "tool"]
            stored = [p.name for p in (w.state / "sessions").glob("*.history.json")
                      if NUMBER in p.read_text(errors="replace")]
            return {
                "alexs_tool_answer": owner,
                "guest_requests": len(guests),
                "guest_requests_with_alexs_number":
                    sum(1 for r in guests if any(NUMBER in t for t in r.all_texts())),
                "raw_requests_with_number": sum(1 for r in guests if NUMBER.encode() in r.raw),
                "guest_lines_with_number_or_text": lines_with(guests, NUMBER, text),
                "robin_saw": [c["body"].get("message") for c in
                              w.bb.calls_where("POST", r"/api/v1/message/text")
                              if c["body"].get("chatGuid") == GUEST_CHAT],
                "history_files_with_number": len(stored),
                "model": s.log,
            }
        finally:
            held.set()


def names_family(ctx, name):
    """A family chat keeps the sender's full name."""
    with World(name, ctx) as w:
        Script(w)
        w.start()
        do(w, "errands-desk", "send_message", {
            "sense": "imessage", "conversation_id": li.CHAT_GUID, "text": "The parcel is here."})
        w.deliver("a-1", "SAY thanks")
        quiet(w, 4, 40)
        alex = w.model.requests_where(lambda r: any("SAY thanks" in t for t in r.all_texts()))
        return {"alex_lines": lines_with(alex, "parcel is here", "errands-desk")}


def names_upgrade(ctx, name):
    """Alex's chat sends Robin a line on the old release; Robin next writes on this one."""
    text = "The table is booked for seven on Saturday, says the organiser."
    now = ctx.bin_dir
    ctx = copy.copy(ctx)
    ctx.bin_dir = OLD
    with World(name, ctx) as w:
        add_guest(w, "friend")
        s = Script(w)
        s.asks["owner"] = [tool("send_message", sense="imessage", conversation_id=GUEST_CHAT,
                                text=text), Reply(text="Passed on.")]
        w.start()
        guest_says(w, "g-1", "SAY hello there")
        quiet(w, 5, 30)
        w.deliver("a-1", "Pass it to Robin. ASK owner")
        quiet(w, 5, 30)
        count = len(w.model.requests)
        w.stop_daemon()
        li._terminate(w.sense, 5)
        ctx.bin_dir = now
        w.start()
        guest_says(w, "g-3", "SAY thanks then")
        quiet(w, 5, 40)
        after = [r for r in w.model.requests[count:]
                 if any("SAY thanks" in t for t in mine(r))]
        return {"guest_requests": len(after), "guest_requests_with_alexs_number":
                sum(1 for r in after if any(NUMBER in t for t in r.all_texts())),
                "guest_lines_with_number_or_text": lines_with(after, NUMBER, text),
                "model": s.log}


def names_cases():
    cases = {}
    if OLD:
        cases["upgrade"] = lambda c: names_upgrade(c, "upgrade")
    for how in ("send", "steer"):
        for running in (False, True):
            n = how + ("run" if running else "idle")
            cases[n] = lambda c, n=n, h=how, r=running: names(c, n, h, r)
    cases["sendacq"] = lambda c: names(c, "sendacq", "send", False, "acquaintance")
    cases["family"] = lambda c: names_family(c, "family")
    return cases


# ---------------------------------------------------------------------------------------------
# #3846: what the heartbeat calls overdue
# ---------------------------------------------------------------------------------------------

FAKE_GH = r'''#!/usr/bin/env python3
"""gh for made-up repositories: a/tool, a/other and a/third."""
import json, os, sys
with open(os.environ["PROBE_GH_LOG"], "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
STATE = {
    "a/tool/issues/1": "merged", "a/tool/issues/2": "open", "a/tool/issues/3": "merged",
    "a/tool/issues/4": "merged", "a/tool/issues/6": "unmerged",
    "a/other/issues/2": "merged", "a/other/issues/3": "merged", "a/other/issues/5": "merged",
    "a/tool/issues/7": "merged", "a/other/issues/7": "locked",
    "a/tool/issues/40": "merged", "a/other/issues/50": "merged", "a/tool/issues/60": "open",
    "a/third/issues/40": "gone",
}
path = next((a for a in sys.argv if a.startswith("repos/")), "")[6:]
if "?state=all" in path:
    repo = path.split("/issues")[0]
    if repo == "a/third":  # this caller can't see it
        sys.stderr.write("gh: Not Found (HTTP 404)\n")
        sys.exit(1)
    print(json.dumps([{"number": 30, "state": "open"}]))
    sys.exit(0)
state = STATE.get(path)
if state == "gone":
    state = None
if state in (None, "locked"):
    code = "404" if state is None else "403"
    print(json.dumps({"message": "Not Found" if state is None else "Forbidden", "status": code}))
    sys.stderr.write(f"gh: {'Not Found' if state is None else 'Forbidden'} (HTTP {code})\n")
    sys.exit(1)
at = "2026-12-20T10:00:00Z"
print(json.dumps({"number": int(path.rsplit("/", 1)[1]),
                  "state": "open" if state == "open" else "closed",
                  "closed_at": None if state == "open" else at, "state_reason": None,
                  "pull_request": {"merged_at": at if state == "merged" else None}}))
'''

ONE = ["a/tool"]
TWO = ["a/tool", "a/other"]
# slug: (repositories on the card, its next step, whether it is past its wait)
CARDS = {
    # The issue's own false alarms.
    "report-from-build": (ONE, "close it once a real report arrives from a build with #1", False),
    "tests-finish": (ONE, "look when #1's tests finish", False),
    "released": (ONE, "tell people when #1 is released", False),
    "merges-and-released": (ONE, "tell people once #1 merges and is released", False),
    "in-a-release": (ONE, "check again when a release has #1 in it", False),
    "installed": (ONE, "try it once #1 is installed here", False),
    # Real waits, still to be told.
    "once-merges": (ONE, "start once #1 merges", True),
    "until": (ONE, "hold until #1", True),
    "until-lands": (ONE, "hold until #1 lands", True),
    "revert": (ONE, "start once the revert of #1 merges", True),
    "both": (ONE, "start once #1 and #3 merge", True),
    "both-word": (ONE, "start once both #1 and #3 merge", True),
    "prs": (ONE, "start once PRs #1 and #3 merge", True),
    "is-merged": (ONE, "start when #1's merged", True),
    "link": (ONE, "start once https://github.com/a/tool/pull/1 merges", True),
    "full": (ONE, "start once a/tool#1 merges", True),
    "unmerged": (ONE, "start once #6 closes", True),
    "one-open": (ONE, "start once #1 and #2 merge", False),
    "open": (ONE, "start once #2 merges", False),
    # A bare number on a card with two repositories.
    "two-only-first": (TWO, "start once #40 merges", True),
    "two-only-second": (TWO, "start once #50 merges", True),
    "two-only-open": (TWO, "start once #60 merges", False),
    "two-hidden": (["a/tool", "a/third"], "start once #40 merges", "asks"),
    "two-both": (TWO, "start once #3 merges", "asks"),
    "two-one-open": (TWO, "start once #2 merges", "asks"),
    "two-locked": (TWO, "start once #7 merges", "asks"),
    "two-neither": (TWO, "start once #99 merges", "asks"),
    "two-full": (TWO, "start once a/other#5 merges", True),
}


def heartbeat(ctx, name, cards, real=False):
    habit = "---\ntitle: Heartbeat\ncadence: 1h\nstatus: active\n---\nLook around.\n"
    with World(name, ctx, habits={"heartbeat.md": habit}) as w:
        s = Script(w)
        gh_log = w.root / "gh.log"
        gh_log.write_text("")
        if not real:
            tools = w.root / "fake"
            tools.mkdir()
            (tools / "gh").write_text(FAKE_GH)
            (tools / "gh").chmod(0o755)
            w.env["PATH"] = f"{tools}:{w.env['PATH']}"
            w.env["PROBE_GH_LOG"] = str(gh_log)
        for slug, (repos, step, _) in cards.items():
            folder = w.bundle / "desk" / "work" / slug
            folder.mkdir(parents=True)
            listed = "".join(f"  - name: {r.split('/')[1]}\n    url: 'https://github.com/{r}.git'\n"
                             for r in repos)
            (folder / "task.md").write_text(
                f"---\nstatus: processing\nrepos:\n{listed}---\n# {slug}\n\n**Next step:** {step}\n")
        w.start_daemon()
        wait_until(lambda: any("[Habit: Heartbeat" in t for r in w.model.requests
                               for t in r.all_texts()), 60)
        quiet(w, 4, 40)
        beats = w.model.requests_where(lambda r: any("[Habit: Heartbeat" in t
                                                     for t in r.all_texts()))
        text = "\n".join(t for t in (beats[0].all_texts() if beats else [])
                         if "[Habit: Heartbeat" in t)
        rows = {}
        for slug, (_, step, want) in cards.items():
            said = [x.strip() for x in text.splitlines() if re.search(rf"work/{slug}\b", x)]
            said = [x for x in said if x.startswith("- card work/")]
            got = "asks" if any("whose repository" in x for x in said) else bool(said)
            rows[slug] = {"next_step": step, "want": want, "got": got, "ok": got == want,
                          "said": [x[:400] for x in said]}
        return {"wrong": [k for k, v in rows.items() if not v["ok"]], "cards": rows,
                "gh_calls": sorted(gh_log.read_text().splitlines()), "beat": text[-5000:],
                "model": s.log}


def heartbeat_cases():
    cases = {}
    slugs = list(CARDS)
    for i in range(0, len(slugs), 4):
        some = {k: CARDS[k] for k in slugs[i:i + 4]}
        cases[f"beat{i // 4}"] = lambda c, n=f"beat{i // 4}", some=some: heartbeat(c, n, some)
    ours = ["ourostack/ouroboros"]
    two = ["ourostack/ouroboros", "ourostack/butler"]
    cases["realgh"] = lambda c: heartbeat(c, "realgh", {
        "report-from-build": (ours, "close it once a real report arrives from a build with #3955",
                              False),
        "once-merges": (ours, "start once #3955 merges", True),
        "two-merged": (two, "start once #3955 merges", True),
        "two-open": (two, "start once #4264 closes", False),
    }, real=True)
    return cases


# ---------------------------------------------------------------------------------------------
# #3798: one-off commands with many background jobs
# ---------------------------------------------------------------------------------------------


def jobs(ctx):
    with World("jobs", ctx) as w:
        Script(w)
        tools = w.root / "wrap"
        tools.mkdir()
        ps_log = w.root / "ps.log"
        ps_log.write_text("")
        (tools / "ps").write_text(f'#!/bin/sh\necho "$*" >> "{ps_log}"\nexec /bin/ps "$@"\n')
        (tools / "ps").chmod(0o755)
        plain = dict(w.env)
        w.start_daemon()
        out = {"times": {}}

        def measure(label):
            for args in (("peer-board", "--json"), ("status", "--json"), ("doctor", "--json")):
                took, code = [], None
                for _ in range(5):
                    at = time.monotonic()
                    code = w.run_cli(*args)[0]
                    took.append(time.monotonic() - at)
                ps_log.write_text("")
                w.env = {**plain, "PATH": f"{tools}:{plain['PATH']}"}
                w.run_cli(*args)
                w.env = plain
                calls = [x for x in ps_log.read_text().splitlines() if "lstart" in x]
                out["times"][f"{label}: {args[0]}"] = {
                    "median_s": round(statistics.median(took), 3), "max_s": round(max(took), 3),
                    "exit": code, "ps_calls_about_jobs": len(calls)}

        def shell(command, tag):
            return do(w, f"shell-{tag}", "shell", {"command": command, "background": True})

        def rows():
            return {j: dict(zip(("pid", "status", "exit", "start"), r)) for j, *r in w.db_rows(
                "SELECT job_id, pid, status, exit_code, start_time_ns FROM jobs")}

        measure("0 jobs, daemon up")
        out["first_job"] = shell("sleep 1500", "0")
        with ThreadPoolExecutor(4) as pool:
            list(pool.map(lambda i: shell("sleep 1500", str(i)), range(1, 50)))
        out["running"] = sum(1 for r in rows().values() if r["status"] == "running")
        measure("50 jobs, daemon up")
        before = set(rows())
        for tag, command in (("ends7", "sleep 25; exit 7"), ("runs", "sleep 1400"),
                             ("dies", "sleep 1401"), ("reused", "sleep 1402")):
            shell(command, tag)
            new = set(rows()) - before
            before |= new
            out.setdefault("named", {})[tag] = sorted(new)
        named = {t: ids[0] for t, ids in out["named"].items() if ids}
        w.stop_daemon()
        measure("50 jobs, daemon down")
        out["after_reads"] = {t: rows()[j] for t, j in named.items()}
        now = rows()
        for tag in ("dies", "reused"):
            pid = now[named[tag]]["pid"]
            for how in (lambda: os.killpg(pid, signal.SIGKILL), lambda: os.kill(pid, signal.SIGKILL)):
                try:
                    how()
                except OSError as err:
                    out.setdefault("kill_errors", []).append(f"{tag}: {err}")
        other = subprocess.Popen(["sleep", "600"])
        con = li.sqlite3.connect(str(w.state / "ouro.db"))
        con.execute("UPDATE jobs SET pid = ? WHERE job_id = ?", (other.pid, named["reused"]))
        con.commit()
        con.close()
        time.sleep(26)
        at = time.monotonic()
        w.start_daemon(90)
        out["daemon_start_s"] = round(time.monotonic() - at, 2)
        time.sleep(3)
        after = rows()
        out["after_restart"] = {t: after[j] for t, j in named.items()}
        out["running_after_restart"] = sum(1 for r in after.values() if r["status"] == "running")
        out["job_status"] = {t: do(w, f"ask-{t}", "job_status", {"job_id": j})["tool"]
                             for t, j in named.items()}
        for r in after.values():
            if r["status"] == "running":
                try:
                    os.killpg(r["pid"], signal.SIGKILL)
                except OSError:
                    pass
        other.kill()
        return out


# ---------------------------------------------------------------------------------------------


def main():
    global OUT, OLD
    parser = argparse.ArgumentParser()
    parser.add_argument("part", choices=("handoff", "names", "heartbeat", "jobs"))
    parser.add_argument("--bin-dir", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--summary")
    parser.add_argument("--only")
    parser.add_argument("--old-bin-dir")
    args = parser.parse_args()
    OLD = Path(args.old_bin_dir).resolve() if args.old_bin_dir else None
    OUT = Path(args.out).resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    bin_dir = Path(args.bin_dir).resolve()
    version = subprocess.run([str(bin_dir / "ouro-v2"), "--version"], capture_output=True,
                             text=True, check=True).stdout.strip()
    print("RUNNING", version, flush=True)
    ctx = li.Context(bin_dir, artifacts_dir=OUT / "worlds")
    (OUT / "worlds").mkdir(exist_ok=True)
    cases = {"handoff": handoff_cases, "names": names_cases, "heartbeat": heartbeat_cases,
             "jobs": lambda: {"jobs": jobs}}[args.part]()
    if args.only:
        cases = {k: v for k, v in cases.items()
                 if k in args.only.split(",") or k[:-1] in args.only.split(",")}
    results = {"version": version, "cases": {}}
    with tempfile.TemporaryDirectory(prefix="probe-desk-") as kept:
        why = li.fetch_desk(ctx, Path(kept))
        if why:
            print("no desk:", why)

        def one(item):
            name, run = item
            try:
                return name, run(ctx)
            except Exception as err:  # noqa: BLE001 - report it and go on
                return name, {"error": f"{type(err).__name__}: {err}",
                              "trace": traceback.format_exc()[-1500:]}
        with ThreadPoolExecutor({"jobs": 1, "handoff": 5}.get(args.part, 3)) as pool:
            for name, got in pool.map(one, cases.items()):
                results["cases"][name] = got
                shown = {k: v for k, v in got.items() if k not in ("model", "journal", "beat")}
                print(f"\n=== {name} [{version}]\n{json.dumps(shown, indent=1)}", flush=True)
    (OUT / "results.json").write_text(json.dumps(results, indent=1))
    if args.summary:
        with open(args.summary, "a") as f:
            f.write(f"### {args.part} on {version}\n\n")
            for name, got in results["cases"].items():
                short = {k: got[k] for k in ("error", "copies", "wakes", "alex_saw", "wrong", "copies_later",
                                             "guest_requests_with_alexs_number") if k in got}
                f.write(f"- `{name}`: {json.dumps(short)}\n")


if __name__ == "__main__":
    main()
