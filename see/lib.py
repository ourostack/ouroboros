"""Drives a released ouro-v2 with a stand-in model and a stand-in BlueBubbles, all on loopback,
with made-up people in a throwaway home. Usage: harness.py <folder with the release> <scenario>..."""
import base64
import json
import os
import pathlib
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = pathlib.Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else pathlib.Path(".")
T0 = time.time()
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)
ROBIN, SAM, PAT = "+15550100001", "+15550100002", "+15550100003"


def log(*a):
    print(f"[{time.time() - T0:7.2f}]", *a, flush=True)


def until(what, test, limit=60):
    end = time.time() + limit
    while time.time() < end:
        got = test()
        if got:
            return got
        time.sleep(0.1)
    log(f"TIMED OUT waiting for {what}")
    return None


class Quiet(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def answer(self, status, body, kind="application/json"):
        raw = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def body(self):
        return self.rfile.read(int(self.headers.get("content-length") or 0))


def serve(handler):
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "\n".join(b.get("text", "") for b in content or [] if isinstance(b, dict))


class Model:
    """Plays a script when a message holds DO:<name>, and says "Noted." to anything else."""

    def __init__(self):
        self.requests, self.scripts, self.begun = [], {}, set()
        self.lock = threading.Lock()
        model = self

        self.ends, self.names = None, False

        class H(Quiet):
            def end_headers(self):
                if model.ends:
                    self.send_header("GitHub-Authentication-Token-Expiration", model.ends)
                super().end_headers()

            def do_GET(self):
                self.answer(200, {"data": [{
                    "id": "gpt-5.5", "supported_endpoints": ["/chat/completions"],
                    "capabilities": {"supports": {"tool_calls": True, "vision": True, "streaming": True},
                                     "limits": {"max_context_window_tokens": 200000,
                                                "max_output_tokens": 16000}}}]})

            def do_POST(self):
                body = json.loads(self.body())
                try:
                    step = model.reply(body)
                    if step.get("think"):
                        time.sleep(step["think"])
                    if step.get("refuse"):
                        return self.answer(step["refuse"], {"error": {"message": step.get("say", "refused")}})
                    if "half" in step:
                        return self.half(step)
                    self.stream(step)
                except (BrokenPipeError, ConnectionResetError):
                    log("model: the daemon hung up")

            def half(self, step):
                raw = "data: " + json.dumps({"id": "x", "model": "gpt-5.5", "choices": [
                    {"index": 0, "delta": {"role": "assistant", "content": step["half"]}}]}) + "\n\n"
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("transfer-encoding", "chunked")
                self.end_headers()
                self.wfile.write(f"{len(raw.encode()):x}\r\n{raw}\r\n".encode())
                self.wfile.flush()
                self.connection.settimeout(step["stall"])
                try:
                    self.connection.recv(1)
                except OSError:
                    pass
                log("model: a stalled reply ended")
                self.close_connection = True

            def stream(self, step):
                delta = {"role": "assistant"}
                if "tool" in step:
                    delta["tool_calls"] = [{"index": 0, "id": step["id"], "type": "function", "function": {
                        "name": step["tool"], "arguments": json.dumps(step["args"])}}]
                else:
                    delta["content"] = step["text"]
                end = "tool_calls" if "tool" in step else "stop"
                chunks = [
                    {"choices": [{"index": 0, "delta": delta}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": end}]},
                    {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}},
                ]
                raw = "".join(f"data: {json.dumps({'id': 'x', 'model': 'gpt-5.5', **c})}\n\n" for c in chunks)
                self.answer(200, (raw + "data: [DONE]\n\n").encode(), "text/event-stream")

        self.port = serve(H)

    def reply(self, body):
        messages = body.get("messages", [])
        at = time.time()
        tools = [t.get("function", t).get("name") for t in body.get("tools") or []]
        log(f"model: asked with {len(messages)} messages, {len(tools)} tools, send_message {'send_message' in tools}; "
            f"opens {text_of(messages[0])[:90]!r}; ends {messages[-1]['role']} {text_of(messages[-1])[-90:]!r}")
        calls = [m for m in messages if m["role"] == "assistant"]
        last = (calls[-1].get("tool_calls") or [{}])[0].get("id", "") if calls else ""
        going = re.match(r"call-(\w+)-(\d+)$", last or "")
        with self.lock:
            if going:
                name, step = going[1], int(going[2]) + 1
            else:
                asked = [n for m in messages if m["role"] == "user" for n in re.findall(r"DO:(\w+)", re.sub(r"(?s)<turn_context.*?</turn_context>", "", text_of(m)))]
                # A side question, such as which notes to read, quotes the message too. Only the turn can send.
                fresh = [n for n in asked if n in self.scripts and n not in self.begun and "send_message" in tools]
                name, step = (fresh[-1], 0) if fresh else (None, 0)
                if name:
                    self.begun.add(name)
            open_texts = []
            if self.names:
                """Says which texts nobody has answered yet in this request, and picks up a script asked for again."""
                for m in messages:
                    if m["role"] == "assistant" and text_of(m).strip():
                        open_texts = []
                    elif m["role"] == "user":
                        open_texts.append(re.sub(r"(?s)<turn_context.*?</turn_context>", "", text_of(m)).strip()[-70:])
                again = [n for t in open_texts for n in re.findall(r"DO:(\w+)", t) if n in self.scripts]
                if not going and again:
                    name, step = again[-1], 0
            self.requests.append({"at": at, "script": name, "step": step, "body": body, "open": open_texts})
        if name is None:
            return {"text": "Noted." + (f" (to: {' | '.join(open_texts)})" if self.names else "")}
        steps = self.scripts[name]
        made = steps[step] if step < len(steps) else {"text": "Noted."}
        made = dict(made(body) if callable(made) else made)
        made["id"] = f"call-{name}-{step}"
        log(f"model: {name} step {step}: {json.dumps({k: v for k, v in made.items() if k != 'id'})[:200]}")
        return made

    def of(self, name):
        return [r for r in list(self.requests) if r["script"] == name]

    def holding(self, words, since=0.0):
        return [r for r in list(self.requests) if r["at"] >= since and words in json.dumps(r["body"], ensure_ascii=False)]


class BlueBubbles:
    def __init__(self):
        self.sent, self.asked, self.files, self.chats, self.calls = [], [], {}, {}, []
        self.lose = lambda said: False
        self.slow = None
        bb = self

        class H(Quiet):
            def parse_request(self):
                ok = super().parse_request()
                if ok:
                    bb.calls.append((time.time(), self.command, urllib.request.unquote(self.path.split("?")[0])))
                return ok

            def do_GET(self):
                path = self.path.split("?")[0]
                if "/attachment/" in path:
                    guid = path.split("/attachment/")[1].split("/")[0]
                    bb.asked.append((time.time(), guid))
                    refuse = bb.files.get(guid, 0)
                    if refuse > 0:
                        bb.files[guid] = refuse - 1
                        return self.answer(500, {"status": 500, "message": "An unhandled error has occurred!",
                                                 "error": {"type": "Server Error",
                                                           "message": "Attachment does not exist in disk!"}})
                    return self.answer(200, PNG, "image/png")
                if path.endswith("/server/info"):
                    return self.answer(200, {"status": 200, "data": {"private_api": True, "helper_connected": True,
                                                                     "computer_id": "twin@mac", "server_version": "1.9.9"}})
                if path.endswith("/icloud/account"):
                    return self.answer(200, {"status": 200, "data": {"apple_id": "twin@example.com",
                                                                     "active_alias": "twin@example.com", "vetted_aliases": []}})
                if "/chat/" in path and not path.endswith("/message"):
                    guid = urllib.request.unquote(path.split("/chat/")[1])
                    return self.answer(200, {"status": 200, "data": {
                        "guid": guid, "displayName": "Trip" if ";+;" in guid else None,
                        "participants": [{"address": p, "service": "iMessage"} for p in bb.chats.get(guid, [guid.split(";")[-1]])]}})
                if "/message/" in path:
                    guid = path.split("/message/")[1]
                    if not any(m["guid"] == guid and not m.get("lost") for m in bb.sent):
                        return self.answer(404, {"status": 404, "data": None})
                    return self.answer(200, {"status": 200, "data": {"guid": guid, "isFromMe": True, "error": 0,
                                                                     "isDelivered": True, "dateDelivered": int(time.time() * 1000)}})
                return self.answer(200, {"status": 200, "data": []})

            def do_POST(self):
                raw = self.body()
                path = self.path.split("?")[0]
                if path.endswith("/message/text"):
                    said = json.loads(raw)
                    if bb.slow:
                        time.sleep(bb.slow)
                    guid = f"out-{len(bb.sent)}"
                    if bb.lose(said):
                        bb.sent.append({"at": time.time(), "chat": said["chatGuid"], "text": said["message"], "guid": guid, "lost": True})
                        log("bluebubbles: put it in the chat and lost the answer")
                        self.close_connection = True
                        return self.connection.shutdown(2)
                    bb.sent.append({"at": time.time(), "chat": said["chatGuid"], "text": said["message"], "guid": guid})
                    log(f"bluebubbles: sent to {said['chatGuid']}: {said['message'][:300]!r}")
                    return self.answer(200, {"status": 200, "data": {
                        "guid": guid, "text": said["message"], "error": 0, "isFromMe": True,
                        "dateCreated": int(time.time() * 1000)}})
                return self.answer(200, {"status": 200, "data": []})

            do_DELETE = do_PUT = do_POST

        self.port = serve(H)


class Agent:
    def __init__(self, name="twin", friends=None, bundle=None, senses=True, home=None, update=False):
        self.home = home or pathlib.Path(tempfile.mkdtemp(prefix="see-", dir="/tmp"))
        self.root = self.home / "AgentBundles" / f"{name}.ouro"
        self.model, self.bb, self.senses = Model(), BlueBubbles(), senses
        self.env = {k: v for k, v in os.environ.items() if not re.search("TOKEN|OURO|GITHUB_", k)}
        self.env |= {"HOME": str(self.home), "TZ": "UTC", "PATH": f"{BIN}:{os.environ['PATH']}"}
        lane = {"provider": "github-copilot", "model": "gpt-5.5"}
        agent = {"name": name, "outward": lane, "inner": lane, "autoUpdate": update,
                 "senses": {"cli": {"enabled": True}, "imessage": {"enabled": senses}}}
        if friends:
            agent["mcpServers"] = {"friends": {"command": "npx", "autoUpdate": False, "sampling": True, "args": [
                "-y", f"@ouro.bot/friends@{friends}", "--dir", str(self.root / "friends")]}}
        self.write("agent.json", json.dumps(agent, indent=1))
        self.write("bundle-meta.json", json.dumps({"bundleSchemaVersion": 3, "engine": "rust-v2"}))
        self.write("psyche/SOUL.md", "You help people.\n")
        self.write("psyche/TACIT.md", "- Be brief.\n")
        for who, handle in (("Robin", ROBIN), ("Sam", SAM), ("Pat", PAT)):
            self.write(f"friends/{who.lower()}.json", json.dumps({
                "id": who.lower(), "name": who, "trustLevel": "family", "kind": "human", "role": "friend",
                "externalIds": [{"provider": "imessage-handle", "externalId": handle,
                                 "linkedAt": "2026-12-01T00:00:00.000Z"}],
                "tenantMemberships": [], "toolPreferences": {}, "notes": {}, "totalTokens": 0,
                "createdAt": "2026-12-01T00:00:00.000Z", "updatedAt": "2026-12-01T00:00:00.000Z", "schemaVersion": 1}))
        for path, text in (bundle or {}).items():
            self.write(path, text)
        self.write("../../cred.json", json.dumps({"token": "x", "base_url": f"http://127.0.0.1:{self.model.port}"}))
        self.write("../../bb.txt", "pw")
        self.write("../../hook.txt", "hook-secret")
        self.cred = self.home / "cred.json"
        self.daemon = self.sense = None

    def write(self, path, text):
        file = (self.root / path).resolve() if ".." in path else self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)
        return file

    def start(self):
        out = open(self.home / "daemon.log", "ab")
        self.daemon = subprocess.Popen(
            [BIN / "ouro-v2", "up", "--foreground", "--bundle", self.root, "--credential-file", self.cred],
            env=self.env, stdout=out, stderr=out, cwd=self.home)
        token = self.root / "state/sense-tokens/imessage.token"
        sock = self.root / "state/sense.sock"
        ok = until("the daemon", lambda: self.daemon.poll() is not None or (sock.exists() and (token.exists() or not self.senses)), 90)
        if not ok or self.daemon.poll() is not None:
            print((self.home / "daemon.log").read_text()[-4000:])
            raise RuntimeError("the daemon did not start")
        status = self.ouro("status", "--json")
        log("status:", re.sub(r"\s+", " ", status)[:500])
        return self

    def start_sense(self, sock=None):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        out = open(self.home / "sense.log", "ab")
        self.sense = subprocess.Popen(
            [BIN / "sense-imessage", "--sense-socket", sock or self.root / "state/sense.sock",
             "--token-file", self.root / "state/sense-tokens/imessage.token",
             "--listen", f"127.0.0.1:{self.port}", "--server-url", f"http://127.0.0.1:{self.bb.port}",
             "--password-file", self.home / "bb.txt", "--webhook-secret-file", self.home / "hook.txt",
             "--staging-dir", self.root / "state/senses/imessage-staging", "--allow-loopback-http"],
            env=self.env, stdout=out, stderr=out, cwd=self.home)
        until("the sense", lambda: '"connected":true' in self.health().replace(" ", "") or '"ok":true' in self.health().replace(" ", ""), 30)
        log("sense health:", self.health()[:400])
        return self

    def health(self):
        try:
            return urllib.request.urlopen(f"http://127.0.0.1:{self.port}/health", timeout=5).read().decode()
        except urllib.error.HTTPError as e:
            return e.read().decode()
        except OSError as e:
            return f"no answer: {e}"

    def ouro(self, *args, limit=120):
        done = subprocess.run([BIN / "ouro-v2", args[0], "--bundle", self.root, *args[1:]],
                              env=self.env, capture_output=True, text=True, timeout=limit, cwd=self.home)
        return done.stdout + done.stderr

    def ask(self, message, session, trust="family", limit=120):
        return self.ouro("run-turn", "--session", session, "--trust", trust, "--message", message,
                         "--credential-file", str(self.cred), "--json", limit=limit)

    def text(self, guid, sender, words, chat=None, sent_at=None, files=None, limit=60, more=None):
        """Posts a text as BlueBubbles does. Answers its reply and how long that took."""
        chat = chat or f"iMessage;-;{sender}"
        data = {"guid": guid, "isFromMe": False, "chatGuid": chat, "handle": {"address": sender, "service": "iMessage"},
                "text": words, "dateCreated": int((sent_at or time.time()) * 1000),
                "chats": [{"guid": chat, "participants": [
                    {"address": p, "service": "iMessage"} for p in self.bb.chats.get(chat, [sender])]}]}
        if files:
            data["attachments"] = [{"guid": f, "mimeType": "image/png", "totalBytes": len(PNG),
                                    "transferName": f"{f}.png"} for f in files]
        data.update(more or {})
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}/webhook",
                                     json.dumps({"type": "new-message", "data": data}).encode(),
                                     {"X-BlueBubbles-Secret": "hook-secret", "content-type": "application/json"})
        began = time.time()
        try:
            with urllib.request.urlopen(req, timeout=limit) as r:
                got = r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            got = e.code, e.read().decode()
        except OSError as e:
            got = 0, str(e)
        return got, time.time() - began

    def warm(self):
        """Sends Pat's hello until it is taken, and waits for its answer, so nothing is under way."""
        until("a first text", lambda: self.text(f"w-{time.time()}", PAT, "Hello")[0][0] == 200, 60)
        until("its answer", lambda: any(m["chat"].endswith(PAT) for m in self.bb.sent), 60)
        time.sleep(2)
        return self

    def stop(self, *which):
        for p in which or (self.sense, self.daemon):
            if p and p.poll() is None:
                p.terminate()
                try:
                    p.wait(20)
                except subprocess.TimeoutExpired:
                    p.kill()

    def tail(self, n=40):
        for name in ("daemon.log", "sense.log"):
            file = self.home / name
            if file.exists():
                print(f"--- {name}\n" + "\n".join(line[:400] for line in file.read_text().splitlines()[-n:]), flush=True)


def run_all(cases):
    """Runs the named cases side by side, each with an agent of its own."""
    print("VERSION", subprocess.run([BIN / "ouro-v2", "--version"], capture_output=True, text=True).stdout.strip(), flush=True)
    chosen = sys.argv[2:] or list(cases)
    def one(name):
        try:
            cases[name]()
        except Exception:
            print(f"RESULT {json.dumps({'case': name, 'trial_broke': traceback.format_exc()[-1500:]})}", flush=True)
    threads = [threading.Thread(target=one, args=(n,)) for n in chosen]
    for t in threads:
        t.start()
    for t in threads:
        t.join()


def result(issue, case, **what):
    print("RESULT " + json.dumps({"issue": issue, "case": case, **what}, ensure_ascii=False), flush=True)


