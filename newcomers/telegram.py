"""A pretend https://api.telegram.org on this Mac. The released programs are unchanged but for one trusted certificate's key, so it can answer them; curl is told to trust it too."""
import certifi, datetime, http.server, json, ssl, subprocess, threading, time, urllib.parse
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

class Telegram:
    token, person_id = "7104428193:AAF3kQ2vXo0made0up0for0a0trial00000", 512204417
    def __init__(self, bin_dir, say):
        self.queue, self.sent, self.next = [], [], 501
        now, day = datetime.datetime.now(datetime.timezone.utc), datetime.timedelta(days=1)
        pem = Path(certifi.where()).read_bytes()
        cn = lambda c: [a.value for a in c.subject.get_attributes_for_oid(x509.NameOID.COMMON_NAME)]
        root = next(c for c in x509.load_pem_x509_certificates(pem) if "Certum Trusted Network CA" in cn(c))
        ca, leaf = rsa.generate_private_key(65537, 2048), rsa.generate_private_key(65537, 2048)
        old, new = (k.public_numbers().n.to_bytes(256, "big") for k in (root.public_key(), ca.public_key()))
        def cert(subject, key, is_ca): return x509.CertificateBuilder().subject_name(subject).issuer_name(root.subject).public_key(key.public_key()).serial_number(x509.random_serial_number()).not_valid_before(now - day).not_valid_after(now + 30 * day).add_extension(x509.BasicConstraints(is_ca, None), True)
        name = x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME, "api.telegram.org")])
        signed = cert(name, leaf, False).add_extension(x509.SubjectAlternativeName([x509.DNSName("api.telegram.org")]), False).sign(ca, hashes.SHA256())
        own = cert(root.subject, ca, True).sign(ca, hashes.SHA256())
        PEM = serialization.Encoding.PEM
        Path("c.pem").write_bytes(signed.public_bytes(PEM)); Path("k.pem").write_bytes(leaf.private_bytes(PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
        for n in ("ouro-v2", "sense-telegram"):
            p = bin_dir / n; b = p.read_bytes(); found = b.count(old); p.unlink(); p.write_bytes(b.replace(old, new)); p.chmod(0o755)
            subprocess.run(["codesign", "--force", "-s", "-", str(p)], check=True, capture_output=True)
            if not found: raise SystemExit(f"{n}: the certificate isn't in this build, so the pretend phone can't work")
        # curl on a Mac reads this file. Ours goes in place of the one it stands in for.
        kept = [c for c in x509.load_pem_x509_certificates(Path("/etc/ssl/cert.pem").read_bytes()) if c.subject != root.subject]
        Path("bundle.pem").write_bytes(b"".join(c.public_bytes(PEM) for c in [own, *kept]))
        subprocess.run(["sudo", "cp", "bundle.pem", "/etc/ssl/cert.pem"], check=True); subprocess.run(["sudo", "chmod", "644", "/etc/ssl/cert.pem"], check=True)
        subprocess.run(["sudo", "sh", "-c", "echo '127.0.0.1 api.telegram.org' >> /etc/hosts; dscacheutil -flushcache"], check=True)
        me = self
        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(s, *a): pass
            def do_POST(s):
                raw = s.rfile.read(int(s.headers.get("content-length") or 0)); u = urllib.parse.urlparse(s.path); token, _, method = u.path.removeprefix("/bot").partition("/")
                try: b = json.loads(raw)
                except ValueError: b = dict(urllib.parse.parse_qsl(raw.decode(errors="ignore") or u.query))
                code, res = 200, True
                if token != me.token: code = 401
                elif method == "getMe": res = {"id": int(me.token.split(":")[0]), "is_bot": True, "first_name": "New agent", "username": "newcomer_agent_bot"}
                elif method == "getWebhookInfo": res = {"url": "", "pending_update_count": 0}
                elif method == "getUpdates":
                    off = int(b.get("offset") or 0); end = time.time() + min(int(b.get("timeout") or 0), 5)
                    while not (res := [x for x in me.queue if x["update_id"] >= off]) and time.time() < end: time.sleep(.2)
                elif method != "sendChatAction" and method.startswith("send") or method == "editMessageText":
                    if str(b.get("chat_id")) == str(me.person_id): me.sent.append(b.get("text"))
                    res = {"message_id": 900 + len(me.sent), "date": int(time.time()), "chat": {"id": int(b["chat_id"]), "type": "private"}, "text": b.get("text")}
                d = json.dumps({"ok": True, "result": res} if code == 200 else {"ok": False, "error_code": 401, "description": "Unauthorized"}).encode()
                s.send_response(code); s.send_header("Content-Type", "application/json"); s.send_header("Content-Length", str(len(d))); s.end_headers(); s.wfile.write(d)
            do_GET = do_POST
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 8443), Handler); tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); tls.load_cert_chain("c.pem", "k.pem")
        server.socket = tls.wrap_socket(server.socket, server_side=True, do_handshake_on_connect=False); threading.Thread(target=server.serve_forever, daemon=True).start()
        self.forward = subprocess.Popen(["sudo", "python3", "-c", FORWARD]); time.sleep(2)
        say("pretend Telegram:", subprocess.run(["/usr/bin/curl", "-sS", f"https://api.telegram.org/bot{self.token}/getMe"], capture_output=True, text=True))
    def write(self, name, text):
        i, self.next = self.next, self.next + 1; who = {"id": self.person_id, "first_name": name}
        self.queue.append({"update_id": i, "message": {"message_id": i, "date": int(time.time()), "chat": {**who, "type": "private"}, "from": {**who, "is_bot": False}, "text": text}})
    def stop(self): self.forward.terminate()
