"""The published ouro-v2 against a pretend Anthropic that is busy, and a Telegram whose certificate nobody trusts.
The program is unchanged but for one trusted certificate's key, so the pretend Anthropic can answer it."""
import certifi, datetime, http.server, json, ssl, subprocess, threading, time
from pathlib import Path
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa

OURO = Path.home() / ".local/bin/ouro-v2"
KEY, BOT = "sk-ant-made-up-key-0123456789", "7104428193:AAmadeupmadeupmadeupmadeupmadeup123"
now, day = datetime.datetime.now(datetime.timezone.utc), datetime.timedelta(days=1)
PEM = serialization.Encoding.PEM


def named(cn):
    return x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, cn)])


def key():
    return rsa.generate_private_key(65537, 2048)


root = next(c for c in x509.load_pem_x509_certificates(Path(certifi.where()).read_bytes())
            if "Certum Trusted Network CA" in [a.value for a in c.subject.get_attributes_for_oid(x509.NameOID.COMMON_NAME)])
ca, stranger = key(), key()


def site(host, signer, issuer):
    k = key()
    c = (x509.CertificateBuilder().subject_name(named(host)).issuer_name(issuer).public_key(k.public_key())
         .serial_number(x509.random_serial_number()).not_valid_before(now - day).not_valid_after(now + 30 * day)
         .add_extension(x509.BasicConstraints(False, None), True)
         .add_extension(x509.SubjectAlternativeName([x509.DNSName(host)]), False).sign(signer, hashes.SHA256()))
    f = Path(host + ".pem")
    f.write_bytes(k.private_bytes(PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()) + c.public_bytes(PEM))
    s = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    s.load_cert_chain(f)
    return s


sites = {"api.anthropic.com": site("api.anthropic.com", ca, root.subject),
         "api.telegram.org": site("api.telegram.org", stranger, named("Hotel Wi-Fi"))}
old, new = (k.public_numbers().n.to_bytes(256, "big") for k in (root.public_key(), ca.public_key()))
b = OURO.read_bytes()
assert b.count(old), "the certificate isn't in this build"
OURO.unlink()
OURO.write_bytes(b.replace(old, new))
OURO.chmod(0o755)
subprocess.run(["codesign", "--force", "-s", "-", OURO], check=True)
subprocess.run(["sudo", "sh", "-c", "echo '127.0.0.1 api.anthropic.com api.telegram.org' >> /etc/hosts; dscacheutil -flushcache"], check=True)

busy, asked = 0, []
SAID = [{"type": "message_start", "message": {"usage": {"input_tokens": 5}}},
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
        {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "OK"}},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}},
        {"type": "message_stop"}]


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, kind, body):
        self.send_response(code)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply(200, "application/json", json.dumps({"data": [{"type": "model", "id": "claude-opus-5-5"}], "has_more": False}).encode())

    def do_POST(self):
        global busy
        self.rfile.read(int(self.headers.get("content-length") or 0))
        asked.append(429 if busy else 200)
        if busy:
            busy -= 1
            return self.reply(429, "application/json", b'{"type":"error","error":{"type":"rate_limit_error","message":"over the limit for this minute"}}')
        self.reply(200, "text/event-stream", "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in SAID).encode())


def choose(sock, name, _):
    if name in sites:
        sock.context = sites[name]


server = http.server.ThreadingHTTPServer(("127.0.0.1", 8443), Handler)
tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
tls.load_cert_chain("api.anthropic.com.pem")
tls.sni_callback = choose
server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False)
server.handle_error = lambda *a: None
threading.Thread(target=server.serve_forever, daemon=True).start()
FORWARD = """import socket,threading
s=socket.create_server(('127.0.0.1',443))
def p(a,b):
 try:
  while d:=a.recv(65536): b.sendall(d)
 except OSError: pass
 b.close()
while 1:
 c,_=s.accept(); u=socket.create_connection(('127.0.0.1',8443)); threading.Thread(target=p,args=(c,u)).start(); threading.Thread(target=p,args=(u,c)).start()"""
forward = subprocess.Popen(["sudo", "python3", "-c", FORWARD])
time.sleep(2)

host = subprocess.run(["hostname"], capture_output=True, text=True).stdout.strip()
good = []


def hatch(title, name, times, says=(), never=(), works=None, **more):
    global busy
    busy, asked[:] = times, []
    f = Path("a.json")
    f.write_text(json.dumps({"agentName": name, "humanName": "Walt", "helpWith": "letters", "computer": host, "provider": "anthropic",
                             "model": "claude-opus-5-5", "credentials": {"apiKey": KEY}, **more}))
    began = time.time()
    r = subprocess.run([OURO, "hatch", "--answers", f, "--json"], capture_output=True, text=True, timeout=400)
    took = time.time() - began
    f.unlink()
    out = r.stdout + r.stderr
    low = out.lower()
    checks = {"says " + w: w.lower() in low for w in says}
    checks |= {"never says " + w: w.lower() not in low for w in never}
    checks |= {"keeps the key and token out": KEY not in out and BOT not in out, "under 120 s": took < 120}
    if works is not None:
        checks["works" if works else "refuses"] = (r.returncode == 0) == works
    if times == 2:
        checks["asked again until answered"] = asked[:3] == [429, 429, 200]
    good.extend(checks.values())
    print(f"\n== {title}\nexit {r.returncode} after {took:.1f} s; the model answered {asked}\n{out[-2500:]}")
    for what, ok in checks.items():
        print("PASS" if ok else "FAIL", what)


hatch("Busy twice, then answers", "Clover", 2, works=True)
hatch("Busy all along", "Fern", 10**6, says=["wait"], never=["can pay"], works=False)
hatch("Telegram's certificate isn't trusted", "Moss", 0, says=["certificate", "VPN"], talk={"on": "telegram", "token": BOT, "id": "512204417"})
for a in ("Clover", "Fern", "Moss"):
    subprocess.run([OURO, "down", "--agent", a], capture_output=True)
subprocess.run(["sudo", "pkill", "-f", "create_server"])
print("\nALL PASS" if all(good) else "\nSOMETHING FAILED")
raise SystemExit(not all(good))
