"""A made-up BlueBubbles server: bb.py <port>. /_set?password=&private=&signed=  /_text?from=&text=  /_seen  /_hooks (no password needed)."""
import json, os, sys, threading, time, urllib.parse, urllib.request
sys.path.insert(0, os.path.dirname(__file__)); import lived, http.server
port = int(sys.argv[1]); C = {"private": True, "signed": True}; HOOKS = []; N = [0]
orig = lived._Server.__init__
lived._Server.__init__ = lambda self, addr, *a, **k: orig(self, ("127.0.0.1", port), *a, **k)
class B(lived.BlueBubblesMock):
    def handle(self, h, m):
        u = urllib.parse.urlsplit(h.path); q = dict(urllib.parse.parse_qsl(u.query)); p = u.path
        if p == "/_set":
            if "password" in q: self.password = q["password"]
            for k in ("private", "signed"):
                if k in q: C[k] = q[k] == "1"
            return h.send_json(200, {"set": q})
        if p == "/_hooks": return h.send_json(200, HOOKS)
        if p == "/_seen": return h.send_json(200, [{"at": c["at_s"], "m": c["method"], "p": c["path"], "s": c["status"], "text": (c["body"] or {}).get("message") if isinstance(c["body"], dict) else None} for c in self.calls])
        if p == "/_text":
            N[0] += 1; g = q.get("guid", f"made-up-{N[0]}"); d = lived.friend_message(g, q["text"]); d["dateCreated"] = int(q.get("sent", d["dateCreated"])); s = json.dumps(d).replace(lived.FRIEND_HANDLE, q["from"]); d = json.loads(s); self.add_inbound(g, q["text"]); out = []
            for w in HOOKS:
                try: r = urllib.request.urlopen(urllib.request.Request(w["url"], json.dumps({"type": "new-message", "data": d}).encode(), {"Content-Type": "application/json"}), timeout=20); out.append([w["url"].split("?")[0], r.status, r.read().decode()[:200]])
                except Exception as e: out.append([w["url"].split("?")[0], str(e)])
            return h.send_json(200, {"guid": g, "posted": out})
        ok = q.get("password", q.get("guid")) == self.password
        if p.startswith("/api/v1/webhook") and ok:
            b = lived.read_request_body(h); self.calls.append({"seq": 0, "at_s": 0, "method": m, "path": p, "query": {}, "authorized": True, "body": None, "status": 200, "outcome": None})
            if m == "GET": return h.send_json(200, {"status": 200, "message": "Success", "data": HOOKS})
            if m == "POST": j = json.loads(b); N[0] += 1; w = {"id": N[0], "url": j["url"], "events": j.get("events", ["*"]), "created": "2026-01-01T00:00:00.000Z"}; HOOKS.append(w); return h.send_json(200, {"status": 200, "message": "Webhook created", "data": w})
            i = int(p.rsplit("/", 1)[1]); HOOKS[:] = [w for w in HOOKS if w["id"] != i]; return h.send_json(200, {"status": 200, "message": "Webhook deleted", "data": None})
        if p == "/api/v1/server/info" and ok:
            return h.send_json(200, {"status": 200, "message": "Success", "data": {"private_api": C["private"], "helper_connected": C["private"], "server_version": "1.9.9", "os_version": "26.0", "proxy_service": "dynamic-dns", "detected_icloud": "agent@example.test" if C["signed"] else None, "detected_imessage": "agent@example.test" if C["signed"] else None}})
        if p == "/api/v1/icloud/account" and ok and not C["signed"]: return h.send_json(200, {"status": 200, "message": "Success", "data": {"apple_id": None, "account_name": None, "active_alias": None, "login_status_message": "Signed out", "vetted_aliases": []}})
        if p == "/api/v1/icloud/account" and ok: return h.send_json(200, {"status": 200, "message": "Success", "data": {"apple_id": "agent@example.test", "account_name": "Made Up", "active_alias": "agent@example.test", "login_status_message": "Connected", "sms_forwarding_capable": False, "sms_forwarding_enabled": False, "vetted_aliases": [{"Alias": "agent@example.test", "Status": 3}]}})
        if p == "/api/v1/message/query" and ok:
            ask = json.loads(lived.read_request_body(h) or b"{}")
            return h.send_json(200, {"status": 200, "message": "Success", "data": [], "metadata": {"offset": 0, "limit": ask.get("limit", 100), "total": 0, "count": 0}})
        if p == "/api/v1/ping" and ok: return h.send_json(200, {"status": 200, "message": "Ping received!", "data": "pong"})
        return super().handle(h, m)
B("right-password").start(); print("bluebubbles up", flush=True); threading.Event().wait()
