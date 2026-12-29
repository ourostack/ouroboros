"""Asks a released ouro-v2, as each kind of person, and shows which tool servers the model is told of."""
import json, os, re, subprocess, sys, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if sys.argv[1] == "tool-server":
    lookup = {"name": "lookup", "description": "Look it up", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True}}
    move = {"name": "move_money", "description": "Move money", "inputSchema": {"type": "object"}, "annotations": {"destructiveHint": True}}
    for line in sys.stdin:
        ask = json.loads(line)
        if "id" not in ask:
            continue
        version = ask.get("params", {}).get("protocolVersion", "2025-06-18")
        result = {"initialize": {"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "x", "version": "1"}},
                  "tools/list": {"tools": [lookup, move]}}.get(ask["method"], {})
        print(json.dumps({"jsonrpc": "2.0", "id": ask["id"], "result": result}), flush=True)
    sys.exit()

binary, fixed = sys.argv[1], sys.argv[2] == "fixed"
asked = []

class Model(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self): self.answer("application/json", b'{"data":[]}')
    def do_POST(self):
        asked.append(self.rfile.read(int(self.headers["content-length"])).decode())
        chunk = {"choices": [{"index": 0, "delta": {"content": "Here now."}, "finish_reason": "stop"}]}
        self.answer("text/event-stream", f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode())
    def answer(self, kind, body):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=model.serve_forever, daemon=True).start()

home = os.path.abspath("home-" + sys.argv[2])
root = home + "/throwaway.ouro"
os.makedirs(root + "/psyche")
open(root + "/psyche/SOUL.md", "w").write("Helpful.")
open(root + "/.gitignore", "w").write("state/\n")
lane = {"provider": "github-copilot", "model": "gemini-4-neon"}
server = {"command": sys.executable, "args": [os.path.abspath(__file__), "tool-server"]}
json.dump({"name": "throwaway", "outward": lane, "inner": lane, "desk": False,
           "mcpServers": {"zebrabrowser": server, "zebrapayments": {**server, "requireApproval": True}}}, open(root + "/agent.json", "w"))
key = json.dumps({"token": "gho_made_up_0123456789", "base_url": f"http://127.0.0.1:{model.server_port}"})
env = {**os.environ, "HOME": home, "OURO_CREDENTIAL_GITHUB_COPILOT": key}
print(subprocess.run([binary, "--version"], capture_output=True, text=True).stdout.strip())
log = open(home + "/log", "w")
daemon = subprocess.Popen([binary, "up", "--foreground", "--allow-env", "--bundle", root], env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
bad = 0
try:
    for _ in range(120):
        if os.path.exists(root + "/state/daemon.json"): break
        time.sleep(0.5)
    time.sleep(10)
    desc = json.load(open(root + "/state/daemon.json"))
    every = {f"mcp__zebra{s}__{t}" for s in ("browser", "payments") for t in ("lookup", "move_money")}
    want = {"family": every, "friend": {"mcp__zebrapayments__move_money"}, "acquaintance": set(), "stranger": set()}
    for trust, wanted in want.items():
        mark = f"marker-{trust}-hello"
        ask = urllib.request.Request(f"http://{desc['addr']}/v1/conversations/{trust}/messages", method="POST",
            data=json.dumps({"message": mark, "trust": trust, "transport": "chat"}).encode(),
            headers={"authorization": "Bearer " + desc["token"], "content-type": "application/json"})
        reply = json.load(urllib.request.urlopen(ask, timeout=90))
        sent = [b for b in asked if mark in b]
        tools = {t["function"]["name"] for b in sent for t in json.loads(b).get("tools", [])}
        named = {n for n in tools if "zebra" in n}
        rest = {w for b in sent for w in re.findall(r"\w*zebra\w*", b)} - named
        ok = bool(sent) and named == wanted and (trust in ("family", "friend") or not rest)
        bad += not ok
        print(f"{'as fixed ' if ok else 'NOT fixed'} {trust:12} requests={len(sent)} tools={len(tools)} server tools={sorted(named)} also named={sorted(rest)} reply={reply.get('text')!r}")
finally:
    daemon.terminate()
    try: daemon.wait(20)
    except subprocess.TimeoutExpired: daemon.kill()
    log.close()
    print("--- log"); print(open(home + "/log").read()[-1500:])
print("Verdict:", "every turn is as the fix promises" if not bad else f"{bad} turns are not as the fix promises")
