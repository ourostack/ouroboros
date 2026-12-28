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

BIN = pathlib.Path(sys.argv[1]).resolve()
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

        class H(Quiet):
            def do_GET(self):
                self.answer(200, {"data": [{
                    "id": "gpt-5.5", "supported_endpoints": ["/chat/completions"],
                    "capabilities": {"supports": {"tool_calls": True, "vision": True, "streaming": True},
                                     "limits": {"max_context_window_tokens": 200000,
                                                "max_output_tokens": 16000}}}]})

            def do_POST(self):
                body = json.loads(self.body())
                try:
                    self.stream(model.reply(body))
                except (BrokenPipeError, ConnectionResetError):
                    log("model: the daemon hung up")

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
        calls = [m for m in messages if m["role"] == "assistant"]
        last = (calls[-1].get("tool_calls") or [{}])[0].get("id", "") if calls else ""
        going = re.match(r"call-(\w+)-(\d+)$", last or "")
        with self.lock:
            if going:
                name, step = going[1], int(going[2]) + 1
            else:
                asked = [n for m in messages if m["role"] == "user" for n in re.findall(r"DO:(\w+)", text_of(m))]
                fresh = [n for n in asked if n in self.scripts and n not in self.begun]
                name, step = (fresh[-1], 0) if fresh else (None, 0)
                if name:
                    self.begun.add(name)
            self.requests.append({"at": at, "script": name, "step": step, "body": body})
        if name is None:
            return {"text": "Noted."}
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
        self.sent, self.asked, self.files, self.chats = [], [], {}, {}
        self.slow = None
        bb = self

        class H(Quiet):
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
                        "participants": [{"address": p, "service": "iMessage"} for p in bb.chats.get(guid, [ROBIN])]}})
                if "/message/" in path:
                    guid = path.split("/message/")[1]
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
        self.model, self.bb = Model(), BlueBubbles()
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
        ok = until("the daemon", lambda: self.daemon.poll() is not None or (sock.exists() and token.exists()), 90)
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

    def text(self, guid, sender, words, chat=None, sent_at=None, files=None, limit=60):
        """Posts a text as BlueBubbles does. Answers its reply and how long that took."""
        chat = chat or f"iMessage;-;{sender}"
        data = {"guid": guid, "isFromMe": False, "chatGuid": chat, "handle": {"address": sender, "service": "iMessage"},
                "text": words, "dateCreated": int((sent_at or time.time()) * 1000),
                "chats": [{"guid": chat, "participants": [
                    {"address": p, "service": "iMessage"} for p in self.bb.chats.get(chat, [sender])]}]}
        if files:
            data["attachments"] = [{"guid": f, "mimeType": "image/png", "totalBytes": len(PNG),
                                    "transferName": f"{f}.png"} for f in files]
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


def result(issue, case, **what):
    print("RESULT " + json.dumps({"issue": issue, "case": case, **what}, ensure_ascii=False), flush=True)


# --- #4073: an edited lesson "didn't stick" -------------------------------------------------------

LESSONS = [
    "When Robin asks about the ferry timetable, open the harbour page first, because the printed leaflet from last spring still shows the old winter sailings.",
    "Never water the orchids on the north windowsill before checking the moisture card, since two of them rotted after somebody topped them up twice in one week.",
    "Before a museum booking goes out, read the opening hours aloud to Sam, who once stood outside a locked gallery for forty minutes in heavy rain.",
    "Invoices from the piano tuner arrive under his daughter's surname, so search for the amount and the month rather than for the name on the van.",
    "Keep the sourdough starter in the lower fridge drawer and write the feeding day on the lid, otherwise nobody remembers whether it was fed on Tuesday.",
    "The garage door code changes on the first of every quarter, therefore ask Pat for the current digits before promising a courier that somebody can open up.",
    "Tell the choir the rehearsal room by its floor and its colour, because three rooms share one number and half the altos went to the wrong building.",
]


def lesson():
    def fresh(which):
        return LESSONS[which]

    def run(case, edits, files=None, want=None):
        a = Agent(senses=False, bundle={
            "psyche/TACIT.md": "# What I learned\n\n" + "\n".join(f"- {x}" for x in LESSONS) + "\n",
            "desk/LESSONS.md": "# Lessons\n\n- Label every spare key with a colour rather than an address, so a lost key opens nothing for whoever finds it on the street.\n",
            **(files or {})})
        steps = [{"tool": t, "args": {k: (v.replace("@", str(a.root)) if k == "path" else v) for k, v in args.items()}}
                 for t, args in edits]
        a.model.scripts["edit"] = steps + [{"text": "Done."}]
        try:
            a.daemon_free = a.ask("DO:edit please", "s1")
            notes = []
            for r in a.model.of("edit"):
                whole = json.dumps(r["body"]["messages"], ensure_ascii=False)
                hits = re.findall(r"[^\\\"]{0,200}didn['’]t stick[^\\\"]{0,60}", whole)
                notes.append(hits[-1] if hits else None)
            outs = [text_of(m)[:160] for m in a.model.of("edit")[-1]["body"]["messages"] if m["role"] == "tool"] if a.model.of("edit") else []
            result("4073", case, expected=want, note_seen=any(notes), notes=notes, tool_results=outs)
            if not a.model.of("edit"):
                print(a.daemon_free[-1500:])
        finally:
            a.stop()

    old, new = "open the harbour page first, because the printed leaflet from last spring still shows", \
               "ring the harbour desk before eight, because its website and leaflet both still show"
    tacit = "@/psyche/TACIT.md"
    run("clause of a long TACIT.md line edited", [("edit_file", {"path": tacit, "old": old, "new": new})], want="no note")
    run("two clauses edited one after the other", [
        ("edit_file", {"path": tacit, "old": old, "new": new}),
        ("edit_file", {"path": tacit, "old": "the old winter sailings", "new": "the winter sailings that stopped running back in March"})], want="no note")
    key = "Label every spare key with a colour rather than an address"
    run("clause of a desk LESSONS.md line edited", [("edit_file", {
        "path": "@/desk/LESSONS.md", "old": "so a lost key opens nothing for whoever finds it on the street",
        "new": "so that somebody finding a lost key outside has no idea which door it opens"})], want="no note")
    changed = fresh(0).replace(old, new)
    run("whole line replaced", [("edit_file", {"path": tacit, "old": fresh(0), "new": changed})], want="no note")
    run("same lesson added again as a new line", [("append_file", {"path": tacit, "content": f"- {changed}\n"})], want="note")
    run("same lesson added beside the old line by edit_file", [("edit_file", {
        "path": tacit, "old": f"- {fresh(1)}", "new": f"- {fresh(1)}\n- {changed}"})], want="note")
    run("same lesson written in another file", [("append_file", {"path": "@/desk/LESSONS.md", "content": f"- {changed}\n"})], want="note")


# --- #4085: a quoted card -------------------------------------------------------------------------

def card():
    head = "---\nschema_version: 1\nstatus: processing\ncreated: 2026-12-20T10:00:00Z\nupdated: 2026-12-24T10:00:00Z\n---\n"
    others = {
        "desk/home/orchids/task.md": f"{head}# Orchids\n\n**Next step:** Repot the two orchids once the bark mix arrives from the nursery.\n",
        "desk/home/piano/task.md": f"{head}# Piano\n\n**Next step:** Ask the tuner whether February suits him for the upright piano.\n",
        "desk/home/choir/task.md": f"{head}# Choir\n\n**Next step:** Print the alto parts before Thursday's rehearsal in the green room.\n",
        "desk/home/garage/task.md": f"{head}# Garage\n\n**Next step:** Collect the new door code from Pat and tell the courier.\n",
        "desk/home/museum/task.md": f"{head}# Museum\n\n**Next step:** Book four gallery tickets for the Sunday morning slot.\n",
    }
    template = "The walnut survey is over, so start the kestrel importer here now with the walnut survey results."
    plain_log = "The walnut survey needs the kestrel importer stopped while it copies walnut results."
    question = "DO:card Should I start the kestrel importer with the walnut survey results here now?"

    def run(case, task, logtext, want):
        a = Agent(senses=False, bundle={**others, "desk/home/survey/task.md": head + task, "desk/home/survey/log.md": logtext})
        a.model.scripts["card"] = [{"text": "Done."}]
        try:
            said = a.ask(question, "s1")
            seen = a.model.of("card")
            quote = None
            if seen:
                whole = "\n".join(text_of(m) for m in seen[0]["body"]["messages"])
                at = whole.find("already says this about it")
                quote = whole[max(0, at - 60):at + 520] if at >= 0 else None
            else:
                print(said[-1500:])
            result("4085", case, expected=want, template_quoted=bool(quote and template in quote), quote=quote)
        finally:
            a.stop()

    quiet = "# Survey\n\n**Next step:** Wait for Sam.\n"
    entry = "## 2026-12-24T09:00:00Z\n\nSend this to the second machine only once the survey there has finished:\n\n"
    for name, block in (("```", f"```text\n{template}\n```\n"), ("~~~", f"~~~\n{template}\n~~~\n"),
                        ("``` inside a list item", f"- the message:\n\n  ```\n  {template}\n  ```\n"),
                        ("indented by four spaces", f"    {template}\n")):
        run(f"template in a {name} block in the log", quiet, "# Log\n\n" + entry + block, "template not quoted")
    run("template in a ``` block in the card", f"# Survey\n\nOnce Sam has finished, send:\n\n```\n{template}\n```\n\n**Next step:** Wait for Sam.\n", "# Log\n", "template not quoted")
    run("a plain log line", quiet, f"# Log\n\n## 2026-12-24T09:00:00Z\n\nOnly while the second machine is up:\n\n{plain_log}\n\n## 2026-12-25T09:00:00Z\n\nCalled Sam about lunch.\n",
        "quoted with 2026-12-24 and 'Only while the second machine is up'")
    run("next step and an older log line both about it",
        "# Survey\n\n**Next step:** Leave the kestrel importer off until Sam confirms the walnut survey results are copied.\n",
        f"# Log\n\n## 2026-12-24T09:00:00Z\n\nStart the kestrel importer now with walnut survey results.\n",
        "next step quoted")


# --- #4035: a handed message ----------------------------------------------------------------------

def handed():
    a = Agent()
    try:
        a.start().start_sense()
        a.ask("Hello", "warm")
        cases = [
            ("word linked", "See desk#3805 first before the flight.", "Morning! See [desk#3805](https://example.com/3805) first before the flight.", "said"),
            ("link dropped", "See [desk#3806](https://example.com/3806) first before the train.", "Morning! See desk#3806 first before the train.", "not said"),
            ("link goes elsewhere", "See [desk#3807](https://example.com/3807) first before the bus.", "Morning! See [desk#3807](https://example.com/9) first before the bus.", "not said"),
            ("opened with And", "The ferry leaves at nine from pier two.", "Your parcel came. And the ferry leaves at nine from pier two.", "said"),
            ("opened with Also", "The museum closes early on Friday afternoon.", "Your parcel came. Also, the museum closes early on Friday afternoon.", "said"),
            ("two words linked", "Read desk#3808 and then ouro#12 before lunch.", "Read [desk#3808](https://example.com/a) and then [ouro#12](https://example.com/b) before lunch.", "said"),
            ("said word for word", "The plumber comes on Wednesday at ten.", "Morning! The plumber comes on Wednesday at ten.", "said"),
            ("left out", "The orchids need repotting before Sunday evening.", "Morning! How are you?", "not said"),
        ]
        for n, (case, give, say, want) in enumerate(cases):
            given = threading.Event()
            began = time.time()
            read = {}

            def busy(body, given=given):
                given.wait(60)
                time.sleep(1)
                return {"tool": "glob", "args": {"pattern": "*.nothing"}}

            def speak(body, say=say, read=read):
                read["it"] = "[from your session" in json.dumps(body)
                return {"text": say}

            def told(body, given=given, read=read):
                read["receipt"] = [text_of(m)[:200] for m in body["messages"] if m["role"] == "tool"][-1:]
                given.set()
                return {"text": "Passed on."}

            a.model.scripts[f"busy{n}"] = [busy, speak]
            a.model.scripts[f"give{n}"] = [
                {"tool": "send_message", "args": {"sense": "imessage", "conversation_id": f"iMessage;-;{ROBIN}", "text": give}}, told]
            a.text(f"r{n}", ROBIN, f"DO:busy{n}")
            until("Robin's turn", lambda: a.model.of(f"busy{n}"))
            a.text(f"s{n}", SAM, f"DO:give{n}")
            until("the reply", lambda: [s for s in a.bb.sent if s["at"] > began and s["chat"].endswith(ROBIN)], 90)
            woke = until("a wake (none is right when it was said)", lambda: a.model.holding("may not have been said", began), 45)
            fresh = [r for r in woke or [] if json.dumps(r["body"]["messages"][-1]).count("may not have been said")]
            result("4035", case, expected=want, woke_agent=bool(fresh), read_before_speaking=read.get("it"),
                   receipt=read.get("receipt"), sent_to_robin=[s["text"] for s in a.bb.sent if s["at"] > began and s["chat"].endswith(ROBIN)])
    finally:
        a.stop()
        a.tail(15)


# --- #4077: a photo that finishes downloading late ------------------------------------------------

def photo():
    """Each case has an agent of its own, so a photo from one can't be taken for another's."""
    pictures = lambda r: [b for m in r["body"]["messages"] if isinstance(m.get("content"), list)
                          for b in m["content"] if isinstance(b, dict) and "image" in b.get("type", "")]
    def go(case, who, files, words, script=None, wait=75, before=None):
        a = Agent()
        try:
            a.start().start_sense()
            if script:
                a.model.scripts["look"] = script
            until("the sense to take texts", lambda: a.text(f"warm-{time.time()}", PAT if who != PAT else SAM, "Hello")[0][0] == 200, 60)
            time.sleep(12)
            began = time.time()
            for f, refuse in files.items():
                a.bb.files[f] = refuse
            answer = a.text(f"m-{case}".replace(" ", "-"), who, words, files=list(files))
            if before:
                before(a)
            first = until("the words", lambda: [r for r in a.model.requests if r["at"] >= began and (words in json.dumps(r["body"]["messages"][-1]) or not words.strip("\ufffc"))], 30)
            session = [r for r in a.model.requests if r["at"] >= began]
            got = until("the photo", lambda: [r for r in a.model.requests if r["at"] >= began and len(pictures(r)) >= len(files)], wait)
            time.sleep(3)
            last = [r for r in a.model.requests if r["at"] >= began]
            counts = [len(pictures(r)) for r in last]
            told = [text_of(r["body"]["messages"][-1])[-500:] for r in last]
            result("4077", case, webhook=answer, words_after_s=round(first[0]["at"] - began, 1) if first else None,
                   photo_after_s=round(got[0]["at"] - began, 1) if got else None, script_step=got and [got[0]["script"], got[0]["step"]],
                   pictures_per_request=counts, asked_bluebubbles=len([1 for at, g in a.bb.asked if at >= began and g in files]),
                   last_messages=told, sent=[s["text"] for s in a.bb.sent if s["at"] >= began])
        finally:
            a.stop()
            a.tail(12)

    def hold(body):
        time.sleep(12)
        return {"tool": "glob", "args": {"pattern": "*.nothing"}}

    def restart(a):
        time.sleep(1)
        a.stop(a.sense)
        time.sleep(1)
        a.start_sense()
        log("the sense was restarted")

    go("photo ready at once", ROBIN, {"p0": 0}, "Zero look at this")
    go("first two requests refused", ROBIN, {"p1": 2}, "One look at this")
    go("first five refused", ROBIN, {"p1b": 5}, "Five look at this")
    go("arrives while a turn runs", SAM, {"p2": 2}, "DO:look at this", [hold, hold, {"text": "I see it."}])
    go("photo with no words", PAT, {"p3": 2}, "\ufffc")
    go("one of two photos late", SAM, {"p4": 0, "p5": 2}, "Two photos here")
    go("sense restarted while waiting", PAT, {"p6": 4}, "Restart look at this", before=restart)
    if "never" in sys.argv:
        go("never comes", ROBIN, {"p7": 10 ** 6}, "Never look at this", wait=17 * 60)


# --- #4009: a request made just as the connection ends --------------------------------------------

class Proxy:
    """Passes a sense's connection on to the daemon. `drop` ends only the sending side, so the
    sense sees the end while its own writes still work, as when a daemon goes away mid-write."""

    def __init__(self, path, to):
        self.to, self.live = str(to), []
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(str(path))
        os.chmod(path, 0o600)
        self.server.listen(8)
        threading.Thread(target=self.take, daemon=True).start()

    def take(self):
        while True:
            sense, _ = self.server.accept()
            daemon = socket.socket(socket.AF_UNIX)
            daemon.connect(self.to)
            self.live.append((sense, daemon))
            for a, b in ((sense, daemon), (daemon, sense)):
                threading.Thread(target=self.pump, args=(a, b), daemon=True).start()

    def pump(self, a, b):
        try:
            while data := a.recv(65536):
                b.sendall(data)
        except OSError:
            pass

    def drop(self):
        for sense, daemon in self.live:
            for s, how in ((sense, socket.SHUT_WR), (daemon, socket.SHUT_RDWR)):
                try:
                    s.shutdown(how)
                except OSError:
                    pass
        self.live.clear()


def drop():
    a = Agent()
    rounds = int(os.environ.get("ROUNDS", "150"))
    try:
        a.start()
        path = a.home / "p.sock"
        proxy = Proxy(path, a.root / "state/sense.sock")
        a.start_sense(path)
        took, answers = [], {}
        lock = threading.Lock()

        def poster(k, stop):
            n = 0
            while not stop.is_set():
                n += 1
                (status, body), s = a.text(f"d-{k}-{n}-{time.time()}", ROBIN, "hello", limit=60)
                with lock:
                    took.append(s)
                    answers[f"{status} {body[:30]}"] = answers.get(f"{status} {body[:30]}", 0) + 1
                time.sleep(0.002)

        stop = threading.Event()
        posters = [threading.Thread(target=poster, args=(k, stop), daemon=True) for k in range(12)]
        for p in posters:
            p.start()
        for n in range(rounds):
            until("a connection", lambda: proxy.live, 45)
            time.sleep(0.15)
            proxy.drop()
            if n % 25 == 0:
                log(f"dropped {n + 1} times; {len(took)} requests; slowest {max(took or [0]):.2f}s")
        stop.set()
        for p in posters:
            p.join(65)
        result("4009", "requests while the connection drops", drops=rounds, requests=len(took),
               waited_over_20s=sum(s > 20 for s in took), over_5s=sum(5 < s <= 20 for s in took),
               slowest_s=round(max(took), 2), answers=answers)
    finally:
        a.stop()
        a.tail(10)


# --- #3603: what friends is told, and when --------------------------------------------------------

def friends():
    a = Agent(friends="0.1.0-alpha.69")
    group = "iMessage;+;chat100"
    a.bb.chats[group] = [ROBIN, SAM]
    def rooms():
        """The room log, one record a line. Lines that aren't records (git's marks, brackets) are skipped."""
        found = []
        for f in sorted((a.root / "friends/_rooms").glob("*.jsonl")):
            for line in f.read_text().splitlines():
                try:
                    found.append(json.loads(line.strip().strip(",")))
                except ValueError:
                    pass
        return found

    try:
        a.start().start_sense()
        until("friends to start", lambda: "mcp__friends__" in json.dumps((a.ask("Hi", f"w{time.time()}"), a.model.requests[-1:])), 120)
        for case, chat, second in (("one person", f"iMessage;-;{ROBIN}", ROBIN), ("group", group, SAM)):
            tag = case.split()[0]
            wrote, joined = threading.Event(), threading.Event()
            mid = {}

            def after_first(body, wrote=wrote, joined=joined, mid=mid, tag=tag):
                wrote.set()
                joined.wait(30)
                time.sleep(1)
                mid["room"] = [e for e in rooms() if f"{tag}" in json.dumps(e)]
                return {"tool": "glob", "args": {"pattern": "*.nothing"}}

            say = lambda words: {"tool": "send_message", "args": {"sense": "imessage", "conversation_id": chat, "text": words}}
            a.model.scripts[tag] = [say(f"{tag}: on it"), after_first, say(f"{tag}: all done"), {"text": ""}]
            asked_at = time.time()
            log("webhook:", a.text(f"{tag}-1", ROBIN, f"twin, {tag} DO:{tag}", chat=chat))
            until("the first send", wrote.is_set)
            late_at = [s for s in a.bb.sent if s["text"].startswith(f"{tag}: on it")][-1]["at"] - 0.5
            log("webhook, late:", a.text(f"{tag}-late", second, f"twin, {tag}: is the late question answered?", chat=chat, sent_at=late_at))
            joined.set()
            until("the second send", lambda: [s for s in a.bb.sent if s["text"].startswith(f"{tag}: all done")])
            time.sleep(12)
            told = [e for e in rooms() if tag in json.dumps(e)]
            sends = {s["text"]: s["at"] for s in a.bb.sent if s["text"].startswith(f"{tag}:")}
            stamp = lambda t: time.strftime("%H:%M:%S", time.gmtime(t)) + f".{int(t % 1 * 1000):03d}Z"
            result("3603", case, asked_at=stamp(asked_at), late_question_sent_at=stamp(late_at),
                   sent={k: stamp(v) for k, v in sends.items()}, told_mid_turn=mid.get("room"), told_after=told)
        print("friends files:", [str(p.relative_to(a.root)) for p in (a.root / "friends").rglob("*") if p.is_file()][:40])
    finally:
        a.stop()
        a.tail(25)


# --- #3998, #4359, #4009: timing of ordinary start and stop is in the runs, not here ---------------

# --- #4071: an agent that is never idle, on a real Mac's launchd ----------------------------------

def update(hours, minutes):
    """The installed build updates itself while two turns are always running. `hours` is how long
    the release has been waiting already; `minutes` how long to watch."""
    home = pathlib.Path.home()
    a = Agent(senses=False, home=home, update=False)
    kept = home / ".ouro-cli/auto-update.json"
    kept.parent.mkdir(exist_ok=True)
    waiting = lambda: kept.write_text(json.dumps({"candidate": "v2-2.0.24", "seen_ms": int((time.time() - hours * 3600) * 1000), "failed": None}))
    ended = threading.Event()
    asked, finals = {}, {}

    def script(name):
        def step(n):
            def play(body):
                asked.setdefault(name, []).append(n)
                ended.wait(4)
                if ended.is_set():
                    finals[name] = finals.get(name, 0) + 1
                    return {"text": f"{name} is finished."}
                return {"tool": "glob", "args": {"pattern": f"*.none{n}"}}
            return play
        return [step(n) for n in range(1000)]

    # A turn cut off in its first step is asked again from the start, so a script may begin twice.
    a.model.begun = type("Never", (set,), {"add": lambda self, name: None})()
    for name in ("long1", "long2"):
        a.model.scripts[name] = script(name)
    label = "bot.ouro.v2.twin"
    plist = home / f"Library/LaunchAgents/{label}.plist"
    plist.parent.mkdir(parents=True, exist_ok=True)
    args = [BIN / "ouro-v2", "up", "--foreground", "--bundle", a.root, "--credential-file", a.cred]
    plist.write_text('<?xml version="1.0"?><plist version="1.0"><dict><key>Label</key>'
                     f"<string>{label}</string><key>RunAtLoad</key><true/><key>KeepAlive</key><true/>"
                     f"<key>StandardOutPath</key><string>{home}/daemon.log</string><key>StandardErrorPath</key><string>{home}/daemon.log</string>"
                     "<key>ProgramArguments</key><array>" + "".join(f"<string>{x}</string>" for x in args) + "</array></dict></plist>")

    def installed():
        return subprocess.run([BIN / "ouro-v2", "--version"], capture_output=True, text=True).stdout.strip().splitlines()[0]

    def status():
        try:
            return json.loads(a.ouro("status", "--json", limit=30))
        except (ValueError, subprocess.TimeoutExpired):
            return {}

    def commit(s):
        return (re.search(r'"commit":\s*"(\w+)"', json.dumps(s)) or [None, None])[1]

    def update_line():
        return [l for l in a.ouro("doctor").splitlines() if re.match(r"\W*update\b", l.strip())]

    def job_log():
        f = a.root / "state/auto-update.log"
        return f.read_text() if f.exists() else ""

    try:
        before = installed()
        subprocess.run(["launchctl", "bootstrap", f"gui/{os.getuid()}", plist], check=True)
        if not until("the daemon", lambda: status().get("data", {}).get("daemon_running"), 120):
            raise RuntimeError("the daemon did not start")
        was = commit(status())
        log("status:", json.dumps(status())[:1500])
        said = {}
        for name in ("long1", "long2"):
            threading.Thread(target=lambda n=name: said.update({n: a.ask(f"DO:{n}", n, limit=7200)[-800:]}), daemon=True).start()
        turns = lambda: json.dumps(status().get("data", {}).get("active_turns"))
        if not until("both turns in the daemon", lambda: all(n in turns() for n in ("long1", "long2")), 60):
            raise RuntimeError("the turns are not in the daemon: " + turns())
        log("active turns:", turns()[:600])
        waiting()
        config = a.root / "agent.json"
        config.write_text(json.dumps({**json.loads(config.read_text()), "autoUpdate": True}))
        log("update --at-lull:", a.ouro("update", "--at-lull")[:600])
        end, seen, moved = time.time() + minutes * 60, None, None
        while time.time() < end:
            now = (installed(), commit(status()), update_line(), kept.read_text() if kept.exists() else None)
            if now != seen:
                log("installed, running, doctor's update line, kept:", *now, "active turns:", turns()[:400])
                seen = now
            if now[0] != before and now[1] not in (None, was) and not moved:
                moved = round(time.time() - T0)
                log("the new release runs; watching three more minutes")
                end = time.time() + 180
            time.sleep(15)
        turns_before_end = {k: len(v) for k, v in asked.items()}
        after = {k: v[-1] for k, v in asked.items()}
        ended.set()
        until("both turns to finish", lambda: len(finals) == 2, 60)
        time.sleep(10)
        result("4071", f"two turns always running, the release has waited {hours} h", before=before, after=installed(),
               moved_after_s=moved, asked=turns_before_end, last_step=after, asked_twice={k: sorted({n for n in v if v.count(n) > 1}) for k, v in asked.items()},
               finished=finals, client_saw=said, update_line=update_line(), job_log=job_log()[-2500:])
        log("doctor:", a.ouro("doctor")[:5000])
    finally:
        subprocess.run(["launchctl", "remove", "bot.ouro.v2.auto-update"])
        subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{label}"])
        a.tail(40)


if __name__ == "__main__":
    print("VERSION", subprocess.run([BIN / "ouro-v2", "--version"], capture_output=True, text=True).stdout.strip(), "from", BIN, flush=True)
    failed = 0
    for name in [n for n in sys.argv[2:] if n != "never" and not n.isdigit()]:
        print(f"\n===== {name}", flush=True)
        try:
            {"lesson": lesson, "card": card, "handed": handed, "photo": photo, "drop": drop, "friends": friends,
             "update": lambda: update(*map(int, sys.argv[3:5]))}[name]()
        except Exception:
            traceback.print_exc()
            failed = 1
    sys.exit(failed)
