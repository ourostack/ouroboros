import json, time, urllib.parse, os, re
def handle(r, host, m, path, body):
    u = urllib.parse.urlsplit(path); q = dict(urllib.parse.parse_qsl(u.query)); p = u.path
    try: j = json.loads(body) if body else {}
    except ValueError: j = dict(urllib.parse.parse_qsl(body.decode("latin1")))
    if host == "registry.npmjs.org":
        v = open(W + "/current").read().strip()
        if "dist-tags" in p: return 200, {"latest": v, "alpha": v}
        return 200, {"name": "@ouro.bot/cli", "dist-tags": {"latest": v, "alpha": v}, "versions": {v: {"name": "@ouro.bot/cli", "version": v}}}
    if host == "api.github.com" and p == "/copilot_internal/user": return 200, {"endpoints": {"api": "http://127.0.0.1:18081"}}
    if host == "api.telegram.org": return telegram(p, {**q, **j})
    if host == "mail.ouro.bot": return proxy(18090, r, m, path, body)
    if host in ("phone.example.com", "bot.example.com"):
        try: return proxy(int(open(W + "/tunnel").read()), r, m, path, body)
        except (OSError, ValueError): return 502, {"error": "tunnel down"}
    if host in ("login.microsoftonline.com", "login.botframework.com", "smba.trafficmanager.net"): return teams(host, p, {**q, **j}, m, j)
    if host == "api.twilio.com": return twilio(r, p, {**q, **j}, m)
    if host == "api.openai.com":
        if "sk-made-up-key" not in str(dict(r.headers)): return 401, {"error": {"message": "Incorrect API key provided.", "type": "invalid_request_error", "code": "invalid_api_key"}}
        if p.startswith("/v1/realtime") and "upgrade" in (r.headers.get("Connection") or "").lower(): return realtime(r, q.get("model", "openai"))
        if p.startswith("/v1/models"): n = p.split("/")[-1]; return 200, {"object": "list", "data": [{"id": x, "object": "model"} for x in ("gpt-realtime", "gpt-realtime-2", "gpt-4o-transcribe", "whisper-1")]} if n == "models" else {"id": n, "object": "model"}
    if host == "api.tavily.com":
        k = str(dict(r.headers)) + body.decode("latin1")
        if "tvly-right-made-up" not in k: return 401, {"detail": {"error": "Unauthorized: missing or invalid API key."}}
        if S.get("down") or os.path.exists(W + "/tavily-down"): return 503, {"detail": {"error": "busy"}}
        return 200, {"query": j.get("query", ""), "follow_up_questions": None, "answer": None, "images": [], "results": [{"title": "Tavily made-up result", "url": "https://example.com/tavily", "content": "FROM-TAVILY words", "score": 0.9, "raw_content": None}], "response_time": 0.1}
    if host == "api.search.brave.com":
        if os.path.exists(W + "/brave-down"): return 503, {"error": "busy"}
        if "BSA-right-made-up" not in str(dict(r.headers)): return 422, {"type": "ErrorResponse", "error": {"id": "x", "status": 422, "code": "SUBSCRIPTION_TOKEN_INVALID", "detail": "The provided subscription token is invalid."}, "time": 1}
        return 200, {"type": "search", "query": {"original": q.get("q", "")}, "web": {"type": "search", "results": [{"title": "Brave made-up result", "url": "https://example.com/brave", "description": "FROM-BRAVE words"}]}}
    if host.endswith(".openai.azure.com"): return azure(r, p, q, m, body)
    return 404, {"error": "no stand-in for " + host}
import urllib.request, urllib.error, base64, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(sys.argv[0]))); import lived
def proxy(port, r, m, path, body):
    q = urllib.request.Request(f"http://127.0.0.1:{port}{path}", body or None, {k: v for k, v in r.headers.items() if k.lower() not in ("host", "content-length", "transfer-encoding", "connection")} | {"X-Forwarded-Proto": "https", "X-Forwarded-Host": r.headers.get("Host", "")}, method=m)
    try: a = urllib.request.urlopen(q, timeout=30)
    except urllib.error.HTTPError as e: a = e
    return a.status if hasattr(a, "status") else a.code, a.read(), {"Content-Type": a.headers.get("Content-Type", "text/plain")}
import hashlib, struct
def realtime(r, name):
    """A made-up realtime session: says it was created and updated, answers a request to speak with a second of silence, and logs what it was asked."""
    c = r.connection; key = r.headers["Sec-WebSocket-Key"]; acc = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
    r.close_connection = True; r.wfile.write(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: %s\r\n\r\n" % acc).encode()); r.wfile.flush()
    def send(o, op=1):
        d = o if isinstance(o, bytes) else json.dumps({"event_id": "e", **o}).encode(); n = len(d)
        r.wfile.write(bytes([128 | op]) + (bytes([n]) if n < 126 else b"~" + struct.pack(">H", n) if n < 65536 else b"\x7f" + struct.pack(">Q", n)) + d); r.wfile.flush()
    def note(t): open(W + "/rt.log", "a").write(json.dumps({"at": round(time.time(), 1), "who": name, "got": t}) + "\n")
    note("opened"); ses = {"type": "realtime", "object": "realtime.session", "id": "s1", "model": name}; send({"type": "session.created", "session": ses})
    try:
        while True:
            a = r.rfile.read(2)
            if len(a) < 2: break
            n = a[1] & 127; n = struct.unpack(">H", r.rfile.read(2))[0] if n == 126 else struct.unpack(">Q", r.rfile.read(8))[0] if n == 127 else n
            k = r.rfile.read(4) if a[1] & 128 else b"\0\0\0\0"; d = bytes(x ^ k[i % 4] for i, x in enumerate(r.rfile.read(n))); op = a[0] & 15
            if op == 8: send(d, 8); break
            if op == 9: send(d, 10); continue
            if op != 1: continue
            e = json.loads(d); t = e.get("type"); note(t if "append" not in t else "audio")
            if t == "session.update": send({"type": "session.updated", "session": {**ses, **e.get("session", {})}})
            if t == "response.create":
                R = {"id": "r1", "object": "realtime.response"}; send({"type": "response.created", "response": {**R, "status": "in_progress", "output": []}})
                for ty in ("response.output_audio.delta",): send({"type": ty, "response_id": "r1", "item_id": "i1", "output_index": 0, "content_index": 0, "delta": base64.b64encode(b"\xff" * 8000).decode()})
                send({"type": "response.output_audio_transcript.done", "response_id": "r1", "item_id": "i1", "output_index": 0, "content_index": 0, "transcript": "Hello from the stand-in."}); send({"type": "response.output_audio.done", "response_id": "r1", "item_id": "i1", "output_index": 0, "content_index": 0})
                send({"type": "response.done", "response": {**R, "status": "completed", "output": []}})
    except (OSError, ValueError, struct.error) as x: note("ended " + str(x))
    note("closed")
def azure(r, p, q, m, body):
    if r.headers.get("api-key") != "azure-right-made-up-key": return 401, {"error": {"code": "401", "message": "Access denied due to invalid subscription key or wrong API endpoint."}}
    if "realtime" in p:
        n = q.get("model") or q.get("deployment") or ""
        if n != "rt-made-up": return 400, {"error": {"code": "OperationNotSupported", "message": "The realtime operation does not work with the specified model"}}
        return realtime(r, "azure " + n)
    if "transcriptions" in p:
        if "transcribe-made-up" not in p and b"transcribe-made-up" not in body: return 404, {"error": {"code": "DeploymentNotFound", "message": "The API deployment for this resource does not exist."}}
        return 400, {"error": {"message": "file is required", "type": "invalid_request_error"}}
    return 404, {"error": {"code": "404", "message": "Resource not found"}}
def twilio(r, p, j, m):
    N = S.setdefault("nums", [{"sid": "PN%032d" % 1, "phone_number": "+12025550101", "friendly_name": "The shop", "voice_url": "https://shop.example.org/ring", "voice_method": "POST", "status_callback": "", "voice_application_sid": "", "trunk_sid": None, "capabilities": {"voice": True, "sms": True}}, {"sid": "PN%032d" % 2, "phone_number": "+12025550102", "friendly_name": "Free", "voice_url": "", "voice_method": "POST", "status_callback": "", "voice_application_sid": "", "trunk_sid": None, "capabilities": {"voice": True, "sms": True}}])
    if p == "/_numbers": return 200, [(n["phone_number"], n["voice_url"]) for n in N]
    a = r.headers.get("Authorization", ""); u = base64.b64decode(a[6:]).decode() if a.startswith("Basic ") else ""
    if u != "AC00000000000000000000000000000001:0123456789abcdef0123456789abcdef": return 401, {"code": 20003, "message": "Authenticate", "more_info": "https://www.twilio.com/docs/errors/20003", "status": 401}
    x = re.search(r"/IncomingPhoneNumbers/(PN\d+)\.json", p)
    if x:
        n = [n for n in N if n["sid"] == x[1]][0]
        if m == "POST":
            for k, v in (("VoiceUrl", "voice_url"), ("VoiceMethod", "voice_method"), ("StatusCallback", "status_callback"), ("VoiceApplicationSid", "voice_application_sid")):
                if k in j: n[v] = j[k]
        return 200, n
    if "IncomingPhoneNumbers.json" in p: return 200, {"incoming_phone_numbers": N, "page": 0, "page_size": 50, "next_page_uri": None}
    if re.fullmatch(r"/2010-04-01/Accounts/AC\d+\.json", p): return 200, {"sid": "AC00000000000000000000000000000001", "status": "active", "friendly_name": "Made up", "type": "Full"}
    return 404, {"code": 20404, "message": "not found", "status": 404}
def teams(host, p, j, m, raw):
    APP, TEN = "11111111-2222-3333-4444-555555555555", "99999999-8888-7777-6666-555555555555"; SVC = "https://smba.trafficmanager.net/amer"
    lived.TEAMS_APP_ID, lived.TEAMS_TENANT = APP, TEN
    if "tm" not in S:
        class T(lived.TeamsMock): url = SVC
        S["tm"] = T(); S["tk"] = "right-secret"
    t = S["tm"]
    if p == "/_secret": S["tk"] = j["s"]; return 200, {}
    if p == "/_chat": return 200, [[a, x[-160:], o] for a, x, o in t.on_screen()] + [{"refused": t.refused}]
    if p == "/_deliver":
        lived.TEAMS_USER = j["user"]; lived.FRIEND_NAME = j["name"]; lived.TEAMS_CHAT = S["tc"] = "a:chat-" + j["user"]; S["n"] = S.get("n", 0) + 1
        a = t.activity("in-%d" % S["n"], j["text"]); b = t.bearer(); b = b[:-8] + "AAAAAAAA" if j.get("forged") else b
        try: x = urllib.request.urlopen(urllib.request.Request(f"http://127.0.0.1:{j['port']}/api/messages", json.dumps(a).encode(), {"Content-Type": "application/json", "Authorization": b}), timeout=25); return 200, {"sense said": x.status}
        except urllib.error.HTTPError as e: return 200, {"sense said": e.code, "why": e.read().decode()[:200]}
        except Exception as e: return 200, {"failed": str(e)}
    if p.endswith("/oauth2/v2.0/token"):
        if j.get("client_id") != APP: return 400, {"error": "unauthorized_client", "error_description": "AADSTS700016: Application with identifier was not found in the directory", "error_codes": [700016]}
        if j.get("client_secret") == "expired-secret": return 401, {"error": "invalid_client", "error_description": "AADSTS7000222: The provided client secret keys for app are expired.", "error_codes": [7000222]}
        if j.get("client_secret") != S["tk"]: return 401, {"error": "invalid_client", "error_description": "AADSTS7000215: Invalid client secret provided.", "error_codes": [7000215]}
        return 200, {"access_token": "teams-token", "token_type": "Bearer", "expires_in": 3600}
    if "openid" in p: return 200, {"issuer": "https://api.botframework.com", "jwks_uri": "https://login.botframework.com/v1/.well-known/keys", "id_token_signing_alg_values_supported": ["RS256"]}
    if p.endswith("/keys"): return 200, {"keys": [{"kty": "RSA", "use": "sig", "kid": "k1", "e": "AQAB", "endorsements": ["msteams"], "n": lived._b64url(t.n.to_bytes((t.n.bit_length() + 7) // 8, "big"))}]}
    lived.TEAMS_CHAT = S.get("tc", "")
    class Hh:
        path = p[len("/amer"):] if p.startswith("/amer") else p
        def send_json(self, c, o): self.r = (c, o)
    h = Hh(); lived.read_request_body, keep = (lambda _: json.dumps(raw).encode()), lived.read_request_body
    try: t.handle(h, m)
    finally: lived.read_request_body = keep
    return h.r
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
