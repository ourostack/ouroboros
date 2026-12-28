"""Stand-ins for outside services on 127.0.0.1:443. Handlers live in handlers.py, read again at each request."""
import http.server, json, os, ssl, sys, threading, time, traceback, urllib.parse
H = os.path.join(os.path.dirname(os.path.abspath(__file__)), "handlers.py")
W = sys.argv[1]; S = {}; L = threading.RLock()
class Srv(http.server.ThreadingHTTPServer):
    daemon_threads = True
    def handle_error(self, r, a): print("conn error", sys.exc_info()[1], flush=True)
class R(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def go(self):
        host = (self.headers.get("Host") or "").split(":")[0]
        n = int(self.headers.get("Content-Length") or 0); body = self.rfile.read(n) if n else b""
        if "chunked" in (self.headers.get("Transfer-Encoding") or ""):
            while True:
                k = int(self.rfile.readline().strip() or b"0", 16); body += self.rfile.read(k); self.rfile.readline()
                if not k: break
        g = {"S": S, "L": L, "W": W}
        try:
            exec(compile(open(H).read(), H, "exec"), g)
            out = g["handle"](self, host, self.command, self.path, body)
        except Exception: traceback.print_exc(); out = (500, {"error": "stand-in broke"})
        if out is None: return
        code, o = out[0], out[1]; hd = out[2] if len(out) > 2 else {}
        d = o if isinstance(o, bytes) else json.dumps(o).encode()
        with open(W + "/net.log", "a") as f: f.write(json.dumps({"at": round(time.time(), 1), "host": host, "m": self.command, "path": self.path, "body": body[:1500].decode("latin1"), "code": code}) + "\n")
        try:
            self.send_response(code); self.send_header("Content-Type", hd.pop("Content-Type", "application/json")); self.send_header("Content-Length", str(len(d)))
            for k, v in hd.items(): self.send_header(k, v)
            self.end_headers(); self.wfile.write(d)
        except OSError: pass
    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = do_HEAD = go
s = Srv((os.environ.get("AT", "0.0.0.0"), 443), R); c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(W + "/ca/leaf.pem", W + "/ca/leaf.key")
s.socket = c.wrap_socket(s.socket, server_side=True, do_handshake_on_connect=False); print("net up", flush=True); s.serve_forever()
