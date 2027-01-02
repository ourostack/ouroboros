"""A pretend https://api.telegram.org on this machine, and an Anthropic and a GitHub Copilot that have the live model answer. Agents only ever hold made-up tokens: the real one stays in this process, and a request to cancel a token is written down and goes nowhere. The released programs are unchanged but for one trusted certificate's key, so it can answer them; curl is told to trust it too."""
import certifi, datetime, http.server, json, os, random, re, socket, ssl, string, subprocess, sys, threading, time, urllib.error, urllib.parse, urllib.request
from pathlib import Path
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa

FORWARD = """import socket,threading
s=socket.create_server(('127.0.0.1',443))
def p(a,b):
 try:
  while d:=a.recv(65536): b.sendall(d)
 except OSError: pass
 b.close()
while 1:
 c,_=s.accept(); u=socket.create_connection(('127.0.0.1',8443)); threading.Thread(target=p,args=(c,u)).start(); threading.Thread(target=p,args=(u,c)).start()"""

WINDOWS, SITES = sys.platform == "win32", ["api.telegram.org", "api.anthropic.com", "api.github.com", "api.githubcopilot.com"]
# This process still needs the real GitHub, so it keeps the addresses from before the stand-ins take the names. The last three are aliases of api.githubcopilot.com, and a Mac follows an alias into /etc/hosts.
REAL = SITES[2:] + [f"api.{plan}.githubcopilot.com" for plan in ("enterprise", "business", "individual")]
_real, _look = {h: socket.getaddrinfo(h, 443, socket.AF_INET, socket.SOCK_STREAM) for h in REAL}, socket.getaddrinfo
socket.getaddrinfo = lambda host, *a, **k: _real.get(host) or _look(host, *a, **k)
# This process checks the real sites against its own list, whatever happens to the machine's while it stands in for them.
class Named(urllib.request.HTTPSHandler):
    def https_open(self, req):
        try: return super().https_open(req)
        except urllib.error.URLError as e: e.site = req.host; raise
urllib.request.install_opener(urllib.request.build_opener(Named(context=ssl.create_default_context(cafile=certifi.where()))))
def github_token(kind="gho_"): return kind + "".join(random.choices(string.ascii_letters + string.digits, k=36 if kind == "gho_" else 82))
def new_token(): return "7104428193:AA" + "".join(random.choices(string.ascii_letters + string.digits, k=33))
def fault(e):
    """What went wrong and where. Never the message: a refused header quotes the token."""
    import traceback
    why = getattr(e, "reason", None)
    said = " " + getattr(why, "verify_message", "") + " from " + getattr(e, "site", "?") if isinstance(why, ssl.SSLError) else ""
    return type(e).__name__ + said + (f" ({type(why).__name__})" if isinstance(why, BaseException) else "") + " at " + " < ".join(f"{Path(f.filename).name}:{f.lineno} {f.name}" for f in reversed(traceback.extract_tb(e.__traceback__)[-6:]))
def as_asked(line, asked):
    """An answer, or one line of a streamed one, with the model the agent asked for and nothing of the relay's own in it."""
    head, data = (b"data: ", line[5:]) if line.startswith(b"data:") else (b"", line)
    try: d = json.loads(data)
    except ValueError: return line
    if not isinstance(d, dict): return line
    for part in (d, d.get("message")):
        if not isinstance(part, dict): continue
        part.pop("copilot_usage", None)
        if "model" in part: part["model"] = asked
    return head + json.dumps(d, separators=(",", ":"), ensure_ascii=False).encode() + (b"\n" if head else b"")
class Telegram:
    token, person_id, owner_id, username = new_token(), 512204417, 700551200, "newcomer_agent_bot"
    def __init__(self, bin_dir, say, anthropic, github):
        self.cancelled, self.billed = [], {}
        self.queue, self.sent, self.next = [], [], 501
        # Juniper's own bot, which the newcomer writes to like anybody Rosa knows.
        self.house_token = "7209915520:AA" + "".join(random.choices(string.ascii_letters + string.digits, k=33)); self.house_queue, self.house_said = [], {}
        now, day = datetime.datetime.now(datetime.timezone.utc), datetime.timedelta(days=1)
        pem = Path(certifi.where()).read_bytes()
        cn = lambda c: [a.value for a in c.subject.get_attributes_for_oid(x509.NameOID.COMMON_NAME)]
        root = next(c for c in x509.load_pem_x509_certificates(pem) if "Certum Trusted Network CA" in cn(c))
        ca, leaf = rsa.generate_private_key(65537, 2048), rsa.generate_private_key(65537, 2048)
        old, new = (k.public_numbers().n.to_bytes(256, "big") for k in (root.public_key(), ca.public_key()))
        def cert(subject, key, is_ca): return x509.CertificateBuilder().subject_name(subject).issuer_name(root.subject).public_key(key.public_key()).serial_number(x509.random_serial_number()).not_valid_before(now - day).not_valid_after(now + 30 * day).add_extension(x509.BasicConstraints(is_ca, None), True)
        own = cert(root.subject, ca, True).sign(ca, hashes.SHA256())
        PEM = serialization.Encoding.PEM
        Path("k.pem").write_bytes(leaf.private_bytes(PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption())); tls = {}
        # Each site has a certificate of its own, as the real ones do.
        for h in SITES:
            signed = cert(x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, h)]), leaf, False).add_extension(x509.SubjectAlternativeName([x509.DNSName(h)]), False).sign(ca, hashes.SHA256())
            Path("c.pem").write_bytes(signed.public_bytes(PEM)); tls[h] = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); tls[h].load_cert_chain("c.pem", "k.pem")
        for n in ("ouro-v2", "sense-telegram"):
            p = bin_dir / (n + ".exe" * WINDOWS); b = p.read_bytes(); found = b.count(old); p.unlink(); p.write_bytes(b.replace(old, new)); p.chmod(0o755)
            if not WINDOWS: subprocess.run(["codesign", "--force", "-s", "-", str(p)], check=True, capture_output=True)
            if not found: raise SystemExit(f"{n}: the certificate isn't in this build, so the pretend phone can't work")
        if WINDOWS:
            with open(os.environ["SystemRoot"] + r"\System32\drivers\etc\hosts", "a") as f: f.write("\n127.0.0.1 " + " ".join(SITES) + "\n")
            subprocess.run(["ipconfig", "/flushdns"], capture_output=True)
        # curl on a Mac reads this file. Ours goes in place of the one it stands in for.
        kept = [] if WINDOWS else [c for c in x509.load_pem_x509_certificates(Path("/etc/ssl/cert.pem").read_bytes()) if c.subject != root.subject]
        Path("bundle.pem").write_bytes(b"".join(c.public_bytes(PEM) for c in [own, *kept]))
        if not WINDOWS: subprocess.run(["sudo", "cp", "bundle.pem", "/etc/ssl/cert.pem"], check=True); subprocess.run(["sudo", "chmod", "644", "/etc/ssl/cert.pem"], check=True)
        if not WINDOWS: subprocess.run(["sudo", "sh", "-c", f"echo '127.0.0.1 {' '.join(SITES)}' >> /etc/hosts; dscacheutil -flushcache"], check=True)
        me = self
        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(s, *a): pass
            def claude(s):
                raw = s.rfile.read(int(s.headers.get("content-length") or 0)); s.close_connection = True
                def answer(code, kind, chunks):
                    s.send_response(code); s.send_header("Content-Type", kind); s.send_header("Connection", "close"); s.end_headers()
                    for c in chunks: s.wfile.write(c); s.wfile.flush()
                wrong = lambda code, kind, why: answer(code, "application/json", [json.dumps({"type": "error", "error": {"type": kind, "message": why}}).encode()])
                if (s.headers.get("x-api-key") or "") not in anthropic["keys"]: return wrong(401, "authentication_error", "invalid x-api-key")
                if s.path.startswith("/v1/models"): return answer(200, "application/json", [json.dumps({"data": [{"type": "model", "id": m} for m in ("claude-opus-5-5", "claude-sonnet-5-6", "claude-sonnet-5-5", "claude-haiku-5-5")], "has_more": False}).encode()])
                if not s.path.startswith("/v1/messages"): return wrong(404, "not_found_error", "not found")
                key, api = anthropic["bearer"](); b = json.loads(raw); asked = str(b.get("model"))
                # One live model answers for all of them, so what the agent asked for, and would be billed for, is written down here.
                if not re.fullmatch(r"claude-(opus|sonnet|haiku|fable)-[0-9-]+", asked): return wrong(404, "not_found_error", f"model: {asked}")
                me.billed[asked] = me.billed.get(asked, 0) + 1; b["model"] = anthropic["model"]
                heads = {**anthropic["headers"], "authorization": f"Bearer {key}", "anthropic-version": s.headers.get("anthropic-version") or "2023-06-01"}
                try:
                    with urllib.request.urlopen(urllib.request.Request(f"{api}/v1/messages", json.dumps(b).encode(), heads), timeout=600) as r: answer(200, r.headers.get("content-type") or "application/json", (as_asked(l, asked) for l in iter(r.readline, b"")))
                except urllib.error.HTTPError as e: say(f"(Anthropic stand-in: HTTP {e.code})"); answer(e.code, "application/json", [e.read()])
            def github(s, host):
                raw = s.rfile.read(int(s.headers.get("content-length") or 0)); s.close_connection = True
                def answer(code, d, kind="application/json"):
                    s.send_response(code); s.send_header("Content-Type", kind); s.send_header("Connection", "close"); s.end_headers()
                    for c in d if not isinstance(d, dict) else [json.dumps(d).encode()]: s.wfile.write(c); s.wfile.flush()
                token = ((s.headers.get("authorization") or "").split() or [""])[-1].removeprefix("exchanged-"); login = github.get(token); path = s.path.split("?")[0]
                if path == "/credentials/revoke":
                    gone = [t for t in github if t in raw.decode(errors="ignore")]; me.cancelled += [github.pop(t) for t in gone]
                    say(f"   (ASKED GITHUB TO CANCEL A TOKEN: {gone and me.cancelled[-len(gone):] or 'one it did not know'})"); return answer(202, {})
                if not login: return answer(401, {"message": "Bad credentials", "status": "401"})
                if host == "api.github.com":
                    if path == "/copilot_internal/v2/token": return answer(200, {"token": "exchanged-" + token, "expires_at": int(time.time()) + 1500, "refresh_in": 1400, "endpoints": {"api": "https://api.githubcopilot.com"}})
                    if path == "/user": return answer(200, {"login": login, "type": "User"})
                    return answer(404, {"message": "Not Found", "status": "404"})
                key, api = anthropic["bearer"](); drop = ("host", "authorization", "content-length", "accept-encoding", "connection")
                heads = {**{k: v for k, v in s.headers.items() if k.lower() not in drop}, "authorization": f"Bearer {key}"}
                try:
                    with urllib.request.urlopen(urllib.request.Request(api + s.path, raw or None, heads, method=s.command), timeout=600) as r: answer(200, iter(lambda: r.read1(65536), b""), r.headers.get("content-type") or "application/json")
                except urllib.error.HTTPError as e: say(f"(Copilot relay: HTTP {e.code})"); answer(e.code, [e.read()])
            def do_POST(s):
                host = (s.headers.get("host") or "").split(":")[0]
                if host in SITES[2:]: return s.github(host)
                if (s.headers.get("host") or "").startswith("api.anthropic.com"): return s.claude()
                raw = s.rfile.read(int(s.headers.get("content-length") or 0)); u = urllib.parse.urlparse(s.path); token, _, method = u.path.removeprefix("/bot").partition("/")
                try: b = json.loads(raw)
                except ValueError: b = dict(urllib.parse.parse_qsl(raw.decode(errors="ignore") or u.query))
                code, res = 200, True
                house = token == me.house_token
                if token != me.token and not house: code = 401
                elif method == "getMe": res = {"id": int(token.split(":")[0]), "is_bot": True, "first_name": "Juniper" if house else "New agent", "username": "juniper_kitchen_bot" if house else me.username}
                elif method == "getWebhookInfo": res = {"url": "", "pending_update_count": 0}
                elif method == "getUpdates":
                    off = int(b.get("offset") or 0); end = time.time() + min(int(b.get("timeout") or 0), 5)
                    while not (res := [x for x in (me.house_queue if house else me.queue) if x["update_id"] >= off]) and time.time() < end: time.sleep(.2)
                elif house and method in ("sendMessage", "editMessageText", "deleteMessage"):
                    mid = int(b.get("message_id") or 0) if method != "sendMessage" else 5000 + len(me.house_said)
                    if method == "deleteMessage": me.house_said[mid] = ("", 0, time.time())
                    else: me.house_said[mid] = (b.get("text") or "", int(b["chat_id"]), time.time()); res = {"message_id": mid, "date": int(time.time()), "chat": {"id": int(b["chat_id"]), "type": "private"}, "text": b.get("text")}
                elif method != "sendChatAction" and method.startswith("send") or method == "editMessageText":
                    if str(b.get("chat_id")) == str(me.person_id): me.sent.append(b.get("text"))
                    res = {"message_id": 900 + len(me.sent), "date": int(time.time()), "chat": {"id": int(b["chat_id"]), "type": "private"}, "text": b.get("text")}
                d = json.dumps({"ok": True, "result": res} if code == 200 else {"ok": False, "error_code": 401, "description": "Unauthorized"}).encode()
                s.send_response(code); s.send_header("Content-Type", "application/json"); s.send_header("Content-Length", str(len(d))); s.end_headers(); s.wfile.write(d)
            do_GET = do_PUT = do_PATCH = do_DELETE = do_POST
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 443 if WINDOWS else 8443), Handler); main = tls[SITES[0]]
        def named(sock, host, _): sock.context = tls.get(host, main)
        main.sni_callback = named
        server.socket = main.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False); threading.Thread(target=server.serve_forever, daemon=True).start()
        server.handle_error = lambda *a: say("   (a program hung up on the stand-in sites)" if isinstance(sys.exc_info()[1], (ConnectionError, ssl.SSLError)) and "urlopen" not in fault(sys.exc_info()[1]) and "bearer" not in fault(sys.exc_info()[1]) else "   (THE RELAY ITSELF FAILED: " + fault(sys.exc_info()[1]) + ")")
        self.forward = None if WINDOWS else subprocess.Popen(["sudo", "python3", "-c", FORWARD]); time.sleep(2)
        if not WINDOWS: say("pretend Telegram:", subprocess.run(["/usr/bin/curl", "-sS", f"https://api.telegram.org/bot{self.token}/getMe"], capture_output=True, text=True))
    def write(self, name, text, house=False, by=None):
        i, self.next = self.next, self.next + 1; who = {"id": by or self.person_id, "first_name": name}
        (self.house_queue if house else self.queue).append({"update_id": i, "message": {"message_id": i, "date": int(time.time()), "chat": {**who, "type": "private"}, "from": {**who, "is_bot": False}, "text": text}})
    def stop(self): self.forward and self.forward.terminate()
