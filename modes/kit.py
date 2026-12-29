"""Shared bits: a made-up agent in a throwaway home, driven through the release gate's fake servers."""
import json, sys, time
from pathlib import Path
import run_lived_in as L

BIN, TAG, OUT = Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3]).resolve()
ctx = L.Context(bin_dir=BIN, artifacts_dir=OUT)

def say(*a):
    print(f"[{TAG}]", *a, flush=True)

def save(name, value):
    (OUT / name).write_text(value if isinstance(value, str) else json.dumps(value, indent=1, ensure_ascii=False))

_n = [0]
def ask(w, words, steps, done="All done.", timeout=60, thread=None):
    """The friend writes `words`; the model makes each tool call in `steps` [(tool, args)], then says `done`.
    Returns what each tool gave back, as the model saw it."""
    _n[0] += 1
    guid, words = f"m-{_n[0]}", f"{words} ({_n[0]})"
    replies = [L.Reply(tool_name=t, tool_args=a) for t, a in steps] + [L.Reply(text=done)]
    start = len(w.model.requests)
    mine = lambda r: words in "\n".join(L.message_text(m) for m in r.messages if m.get("role") == "user")
    fresh = {"n": 0}
    w.model.add_sequence(words, lambda r: mine(r) and r.final_role() in ("user", "tool"), replies)
    w.model.rules.insert(0, w.model.rules.pop())
    w.deliver(guid, words, thread)
    key = L.imessage_turn_key(guid)
    ok = L.wait_until(lambda: w.turn_status(key) in ("completed", "failed"), timeout)
    seen = [r for r in w.model.requests[start:] if mine(r)]
    out = [L.message_text(m) for m in (seen[-1].messages if seen else []) if m.get("role") == "tool"][-len(steps):] if steps else []
    if not ok: say("the turn did not finish:", words, w.turn_status(key), w.turn_error(key))
    w.model.rules.pop(0)
    return out, guid, seen

def trust(w, level):
    p = w.bundle / "friends" / f"{L.FRIEND_ID}.json"; f = json.loads(p.read_text()); f["trustLevel"] = level; p.write_text(json.dumps(f))

# Newer releases look a reply's target up in BlueBubbles before sending; the release gate's fake doesn't answer that.
_handle = L.BlueBubblesMock.handle
def handle(s, h, method):
    if method == "POST" and h.path.split("?")[0] == "/api/v1/message/query":
        q = json.loads(L.read_request_body(h) or b"{}"); pre = (q.get("where") or [{}])[0].get("args", {}).get("prefix")
        rows = []
        if pre and q.get("chatGuid") == L.CHAT_GUID:
            p = pre.rstrip("%").lower()
            rows = [{"originalROWID": b.seq, "guid": b.guid, "chats": [{"guid": L.CHAT_GUID}]} for b in s.snapshot_bubbles() if b.guid.lower().startswith(p)]
        return h.send_json(200, {"status": 200, "message": "Success", "data": rows, "metadata": {"limit": q.get("limit"), "offset": 0, "total": len(rows), "count": len(rows)}})
    return _handle(s, h, method)
L.BlueBubblesMock.handle = handle
