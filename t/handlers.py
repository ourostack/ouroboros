import json, time, urllib.parse, os, re
def handle(r, host, m, path, body):
    u = urllib.parse.urlsplit(path); q = dict(urllib.parse.parse_qsl(u.query)); p = u.path
    try: j = json.loads(body) if body else {}
    except ValueError: j = dict(urllib.parse.parse_qsl(body.decode("latin1")))
    if host == "registry.npmjs.org":
        v = open(W + "/current").read().strip()
        if "dist-tags" in p: return 200, {"latest": v, "alpha": v}
        return 200, {"name": "@ouro.bot/cli", "dist-tags": {"latest": v, "alpha": v}, "versions": {v: {"name": "@ouro.bot/cli", "version": v}}}
    if host == "api.telegram.org": return telegram(p, {**q, **j})
    return 404, {"error": "no stand-in for " + host}
BOTS = {"700000001:AAmade-up-token-one-0000000000000000": ("ada_test_bot", 700000001), "700000002:AAmade-up-token-two-0000000000000000": ("bea_test_bot", 700000002)}
def telegram(p, j):
    m = re.match(r"/(file/)?bot([^/]+)/(\w+)", p)
    if p.startswith("/_say"):  # /_say?bot=<id>&from=<id>&text=
        with L:
            n = S["n"] = S.get("n", 100) + 1
            f = {"id": int(j["from"]), "is_bot": False, "first_name": j.get("name", "Made Up")}
            S.setdefault("up" + j["bot"], []).append({"update_id": n, "message": {"message_id": n, "from": f, "chat": {**f, "type": "private"}, "date": int(time.time()), "text": j["text"]}})
        return 200, {"queued": n}
    if p.startswith("/_sent"): return 200, S.get("sent", [])
    if not m or m[2] not in BOTS: return 401, {"ok": False, "error_code": 401, "description": "Unauthorized"}
    name, bid = BOTS[m[2]]; w = m[3].lower()
    if w == "getme": return 200, {"ok": True, "result": {"id": bid, "is_bot": True, "first_name": name, "username": name, "can_join_groups": True, "can_read_all_group_messages": False, "supports_inline_queries": False}}
    if w == "getwebhookinfo": return 200, {"ok": True, "result": {"url": S.get("hook", ""), "has_custom_certificate": False, "pending_update_count": 0}}
    if w == "getupdates":
        end = time.time() + min(int(j.get("timeout", 0) or 0), 20); off = int(j.get("offset", 0) or 0)
        while True:
            with L:
                a = [x for x in S.get("up" + str(bid), []) if x["update_id"] >= off]
            if a or time.time() >= end: return 200, {"ok": True, "result": a}
            time.sleep(0.3)
    if w.startswith("send") or w.startswith("edit"):
        with L:
            n = S["n"] = S.get("n", 100) + 1; S.setdefault("sent", []).append({"bot": name, "how": m[3], "at": round(time.time(), 1), **{k: j[k] for k in j if k in ("chat_id", "text", "action", "message_id")}})
        if w == "sendchataction": return 200, {"ok": True, "result": True}
        return 200, {"ok": True, "result": {"message_id": n, "date": int(time.time()), "chat": {"id": int(j.get("chat_id", 0)), "type": "private"}, "text": j.get("text", "")}}
    return 200, {"ok": True, "result": True}
