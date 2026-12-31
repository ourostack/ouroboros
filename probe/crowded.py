"""The released ouro-v2 under crowding: made-up agents, a stand-in model and stand-in chat senses, all on loopback.

crowded.py <release bin dir> <work dir> <case: crowded | crowded-restart | doctor | long-turn>

Exits 0 when the case holds, 3 when both the busy chat and an unrelated one were refused a message (what the release
before the fix does), and 1 on anything else.
"""
import collections, http.server, json, os, re, socket, sqlite3, subprocess, sys, threading, time, urllib.request, urllib.error

BINS, WORK, CASE = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2]), sys.argv[3]
os.makedirs(WORK)
START = time.time()
BACKPRESSURE = -32012
MARK = re.compile(r"\b(?:FU|HOLD|ASK)-[a-z]*\d+\b")
# What the agent is told about its other chats (this block, and later "- " lines) quotes them, so this chat didn't say it.
CONTEXT = re.compile(r"<turn_context\b.*?</turn_context>", re.S)
FOLLOW_UPS = [f"FU-{n:03}" for n in range(1, 101)]


def say(*a):
    print(f"[{time.time() - START:7.1f}s]", *a, flush=True)


def check(what, holds, detail=""):
    say("ok:  " if holds else "FAIL:", what, "" if holds else detail)
    assert holds, what


def until(what, seconds, look):
    end = time.time() + seconds
    while time.time() < end:
        if look():
            return say("ok:  ", what)
        time.sleep(0.5)
    raise AssertionError("never: " + what)


class Refused(Exception):
    pass


class Model:
    """Answers each request with the markers it hasn't answered yet. One that holds a HOLD marker waits for the gate."""

    def __init__(self):
        self.gate, self.lock, self.asked, self.n = threading.Event(), threading.Lock(), [], 0
        model = self

        class Server(http.server.ThreadingHTTPServer):
            request_queue_size, daemon_threads = 256, True

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                data = json.dumps({"data": [{"id": "probe-model", "supported_endpoints": ["/chat/completions"]}]}).encode()
                self.send_response(200)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def event(self, delta, finish=None):
                body = {"id": "x", "model": "probe-model", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
                self.wfile.write(f"data: {json.dumps(body)}\n\n".encode())
                self.wfile.flush()

            def do_POST(self):
                req = json.loads(self.rfile.read(int(self.headers["content-length"])))
                if not self.path.endswith("/chat/completions"):
                    say("model asked on an unexpected path", self.path)
                    return self.send_error(404)
                turns = [(m["role"], words(m.get("content"))) for m in req["messages"]]
                heard = [m for role, text in turns if role == "user" for m in MARK.findall(text)]
                last = max([i for i, (role, _) in enumerate(turns) if role == "assistant"], default=-1)
                new = list(dict.fromkeys(m for role, text in turns[last + 1:] if role == "user" for m in MARK.findall(text)))
                with model.lock:
                    model.n += 1
                    n = model.n
                    model.asked.append({"n": n, "heard": heard, "new": new, "last": "\n".join(text for role, text in turns[last + 1:] if role == "user")[-1500:]})
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                try:
                    self.event({"role": "assistant"})
                    # Thinking aloud keeps a held turn alive, as a slow model's would.
                    while any(m.startswith("HOLD") for m in new) and not model.gate.wait(2):
                        self.event({"reasoning_content": "."})
                    self.event({"content": f"reply {n}: " + (" ".join(new) or "nothing new")})
                    self.event({}, "stop")
                    self.wfile.write(b"data: [DONE]\n\n")
                except OSError:
                    pass

        self.server = Server(("127.0.0.1", 0), H)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def saw(self, marker):
        with self.lock:
            return any(marker in a["new"] for a in self.asked)

    def last_heard(self, marker):
        with self.lock:
            return next(a["heard"] for a in reversed(self.asked) if marker in a["heard"])


def words(content):
    if not isinstance(content, str):
        content = "\n".join(b.get("text", "") for b in content or [] if isinstance(b, dict))
    return "\n".join(line for line in CONTEXT.sub("", content).splitlines() if not line.startswith("- "))


class Sense:
    """A chat sense over the daemon's own Sense Protocol socket. It keeps what the agent said."""

    def __init__(self, name):
        self.name, self.said, self.keys = name, [], collections.Counter()
        self.sock = None

    def connect(self, root):
        path, token = f"{root}/state/sense.sock", f"{root}/state/sense-tokens/{self.name}.token"
        until(f"{self.name} has a socket and token", 60, lambda: os.path.exists(path) and os.path.exists(token))
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(path)
        self.lock, self.waits, self.ids, sock = threading.Lock(), {}, 0, self.sock
        threading.Thread(target=self.read, args=(sock,), daemon=True).start()
        caps = {k: False for k in ("threading", "typing", "reactions", "streaming_edits", "media_upload", "voice_realtime", "composed_ui")}
        got = self.ask("sense.handshake", {"sense_id": self.name, "protocol_version": "1.0", "capabilities": {**caps, "actions": []},
                                           "max_inflight": 16, "token": open(token).read().strip()})
        assert "result" in got, got
        threading.Thread(target=self.beat, args=(sock,), daemon=True).start()

    def write(self, frame):
        with self.lock:
            self.sock.sendall((json.dumps({"jsonrpc": "2.0", **frame}) + "\n").encode())

    def beat(self, sock):
        while self.sock is sock:
            try:
                self.write({"method": "sense.health", "params": {"status": "running", "inflight": 0, "counters": {}}})
            except OSError:
                return
            time.sleep(5)

    def read(self, sock):
        try:
            for line in sock.makefile("r", encoding="utf-8"):
                f = json.loads(line)
                if "method" not in f:
                    done, box = self.waits.pop(f["id"])
                    box.update(f)
                    done.set()
                elif f.get("id") is not None:
                    self.answer(f)
        except (OSError, ValueError):
            pass

    def answer(self, f):
        p = f.get("params") or {}
        if f["method"] == "sense.outbound":
            self.keys[p["idempotency_key"]] += 1
            self.said.append({"at": time.time(), "chat": p["conversation_id"], "text": p["text"], "key": p["idempotency_key"]})
            return self.write({"id": f["id"], "result": {"external_message_id": f"m{len(self.said)}", "delivered_at": int(time.time() * 1000)}})
        self.write({"id": f["id"], "error": {"code": -32004, "message": "unsupported"}})

    def ask(self, method, params):
        done, box = threading.Event(), {}
        with self.lock:
            self.ids += 1
            n = self.ids
            self.waits[n] = (done, box)
        self.write({"id": n, "method": method, "params": params})
        assert done.wait(60), f"no answer to {method}"
        return box

    def hear(self, chat, who, text, key=None):
        got = self.ask("sense.inbound", {"idempotency_key": key or f"{chat}/{text.split()[0]}", "transport": self.name, "conversation_id": chat,
                                         "sender_external_id": who, "sent_at": int(time.time() * 1000), "content_blocks": [{"kind": "text", "text": text}],
                                         "attachments": [], "transport_meta": {}})
        if got.get("error", {}).get("code") == BACKPRESSURE:
            raise Refused(f"{self.name} {chat} {text[:12]}: {got['error']}")
        assert "result" in got, got
        return got["result"]

    def in_chat(self, chat):
        return [s["text"] for s in self.said if s["chat"] == chat]


class Agent:
    def __init__(self, name, synthetic):
        self.name, self.synthetic = name, synthetic
        self.home = os.path.join(WORK, name)
        self.root = os.path.join(self.home, name + ".ouro")
        self.env = {k: v for k, v in os.environ.items() if not k.endswith("_TOKEN")}
        self.env["HOME"] = self.home
        self.daemon = self.sense = None
        os.makedirs(self.root)

    def write(self, path, body):
        path = os.path.join(self.root, path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        open(path, "w").write(body if isinstance(body, str) else json.dumps(body))

    def make(self, senses):
        lane = {"provider": "synthetic", "model": "s"} if self.synthetic else {"provider": "github-copilot", "model": "probe-model"}
        self.write("agent.json", {"name": self.name, "outward": lane, "inner": lane, "desk": False, "sync": {"enabled": False},
                                  "senses": {s: {"enabled": True} for s in senses}})
        self.write("psyche/SOUL.md", "Helpful.")
        self.write(".gitignore", "state/\n")

    def friend(self, name, trust, kind="human", **ids):
        self.write(f"friends/{name.lower()}.json", {"id": name.lower(), "name": name, "kind": kind, "trustLevel": trust,
                                                    "externalIds": [{"provider": p, "externalId": i} for p, i in ids.items()]})

    def did(self):
        out = subprocess.run([BINS + "/sense-a2a", "identity", "--agent-name", self.name, "--plaintext-key-dir", self.home + "/keys", "--json"],
                             env=self.env, capture_output=True, text=True)
        assert out.returncode == 0, out.stderr
        return json.loads(out.stdout)["did"]

    def spawn(self, log, args):
        out = open(os.path.join(WORK, f"{self.name}-{log}.log"), "a")
        return subprocess.Popen(args, env=self.env, stdin=subprocess.DEVNULL, stdout=out, stderr=out)

    def up(self):
        env = self.env
        if not self.synthetic:
            env["OURO_CREDENTIAL_GITHUB_COPILOT"] = json.dumps({"token": "made-up", "base_url": MODEL.url})
        self.daemon = d = self.spawn("daemon", [BINS + "/ouro-v2", "up", "--foreground", "--synthetic" if self.synthetic else "--allow-env",
                                                "--bundle", self.root])

        def ready():
            assert d.poll() is None, f"{self.name}'s daemon exited"
            for at in ("state/daemon.json", "state/ouro-daemon.json"):
                try:
                    self.desc = json.load(open(os.path.join(self.root, at)))
                    return self.desc["pid"] == d.pid and self.call("GET", "/v1/health")[0] == 200
                except (OSError, ValueError, KeyError):
                    pass

        until(f"{self.name}'s daemon answers", 90, ready)

    def a2a(self, port):
        self.sense = self.spawn("a2a", [BINS + "/sense-a2a", "--sense-socket", self.root + "/state/sense.sock", "--token-file",
                                        self.root + "/state/sense-tokens/a2a.token", "--agent-name", self.name, "--listen", f"127.0.0.1:{port}",
                                        "--public-url", f"http://127.0.0.1:{port}", "--seen-dir", self.root + "/state/senses/a2a/seen",
                                        "--plaintext-key-dir", self.home + "/keys"])
        self.linked()

    def linked(self):
        until(f"{self.name}'s a2a sense is linked", 90, lambda: any(
            s["id"] == "a2a" and s.get("connected") for s in self.call("GET", "/v1/senses")[1].get("senses", [])))

    def kill(self, *what):
        for p in what or (self.sense, self.daemon):
            if p and p.poll() is None:
                p.kill()
                p.wait()

    def call(self, verb, path, body=None):
        base = self.desc.get("base_url") or f"http://{self.desc['addr']}"
        r = urllib.request.Request(base + path, method=verb, data=json.dumps(body).encode() if body is not None else None,
                                   headers={"authorization": "Bearer " + self.desc["token"], "content-type": "application/json"})
        try:
            with urllib.request.urlopen(r, timeout=120) as a:
                return a.status, json.load(a)
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def tell(self, did, text):
        ask = json.dumps({"sense": "a2a", "conversation_id": did, "text": text})
        got = self.call("POST", "/v1/conversations/desk/messages", {"message": "/tool send_message " + ask, "trust": "family"})
        say(self.name, "sent", text, "->", json.dumps(got)[:400])

    def journal(self):
        """Each message the daemon wrote down, by the key its sense gave it: how many rows, and how its turn ended."""
        c = sqlite3.connect(f"file:{self.root}/state/ouro.db?mode=ro", uri=True, timeout=30)
        try:
            rows = c.execute("SELECT i.transport, i.payload, t.status FROM inbound_journal i LEFT JOIN turn_attempts t ON t.inbound_key=i.idempotency_key").fetchall()
        finally:
            c.close()
        out = collections.defaultdict(list)
        for transport, payload, status in rows:
            params = json.loads(payload).get("params") or {}
            out[(transport, params.get("idempotency_key"))].append(status)
        return out

    def doctor(self, sense, show=True):
        got = subprocess.run([BINS + "/ouro-v2", "doctor", "--bundle", self.root, "--json"], env=self.env, capture_output=True, text=True)
        try:
            found = [d for d in walk(json.loads(got.stdout)) if d.get("sense") == sense and "says" in d]
        except ValueError:
            found = []
        assert found, f"doctor names no {sense}: {got.stdout[-1500:]} {got.stderr[-1500:]}"
        if show:
            say(f"doctor on {sense}:", json.dumps({k: found[0].get(k) for k in ("ok", "code", "says", "fix")}))
        return found[0]


def walk(v):
    if isinstance(v, dict):
        yield v
    for x in v.values() if isinstance(v, dict) else v if isinstance(v, list) else ():
        yield from walk(x)


def once_each(chat, sense, markers):
    """Nothing lost and nothing repeated: written down once, a finished turn, one reading, one delivered reply."""
    def finished():
        rows = twin.journal()
        return all(rows[(sense.name, f"{chat}/{m}")] == ["completed"] for m in markers)
    try:
        until("every message is written down once and its turn finished", 240, finished)
    except AssertionError:
        rows = twin.journal()
        say({m: rows[(sense.name, f"{chat}/{m}")] for m in markers if rows[(sense.name, f"{chat}/{m}")] != ["completed"]})
        raise
    time.sleep(20)  # long enough for a second answer to show itself
    heard = collections.Counter(MODEL.last_heard(markers[0]))
    wrong = {m: heard[m] for m in markers if heard[m] != 1}
    check(f"the chat's transcript holds each of its {len(markers)} messages once", not wrong, wrong)
    said = collections.Counter(m for t in sense.in_chat(chat) for m in MARK.findall(t))
    wrong = {m: said[m] for m in markers if said[m] != 1}
    say(len(sense.in_chat(chat)), "replies reached the chat")
    check("one delivered reply covers each message, and no message has two", not wrong, wrong)
    twice = {k: n for k, n in sense.keys.items() if n != 1}
    check(f"{sense.name} was given no send twice", not twice, twice)


def crowd(restart):
    """One chat's turn runs while 100 more messages come in, and other chats still get theirs."""
    text, other = Sense("imessage"), Sense("teams")
    twin.make(["imessage", "teams"])
    twin.friend("Casey", "friend", imessage="+15550100001")
    twin.friend("Robin", "family", teams="robin-made-up", imessage="+15550100002")
    twin.up()
    text.connect(twin.root)
    other.connect(twin.root)
    text.hear("chat-busy", "+15550100001", "HOLD-1 start on this")
    until("the busy chat's turn is running", 60, lambda: MODEL.saw("HOLD-1"))

    def others(n):
        for sense, chat, who in ((other, "robin-chat", "robin-made-up"), (text, "chat-robin", "+15550100002")):
            mark, began = f"ASK-{n}", time.time()
            ack = sense.hear(chat, who, f"{mark} are you there?")
            check(f"{sense.name} from an unrelated person is let in", ack["accepted"] and not ack["duplicate"], ack)
            until(f"and answered on {sense.name}", 60, lambda: any(mark in t for t in sense.in_chat(chat)))
            say(f"answered after {time.time() - began:.1f}s")
        check("the busy chat's turn was still running", not MODEL.gate.is_set() and not text.in_chat("chat-busy"), text.in_chat("chat-busy"))

    first = FOLLOW_UPS[:50] if restart else FOLLOW_UPS
    for i, m in enumerate(first):
        try:
            ack = text.hear("chat-busy", "+15550100001", f"{m} one more thing")
        except Refused as busy:
            say(f"the busy chat's follow-up {i + 1} was refused:", busy)
            try:
                other.hear("robin-chat", "robin-made-up", "ASK-9 are you there?")
            except Refused as too:
                say("and so was an unrelated person's message:", too)
                raise
            raise AssertionError("only the busy chat was refused")
        assert ack["accepted"] and not ack["duplicate"], (m, ack)
    say(f"ok:   all {len(first)} follow-ups accepted while the turn ran")
    others(1)
    if restart:
        twin.kill(twin.daemon)
        say("killed the daemon with", len(first), "follow-ups waiting")
        asked = MODEL.n
        twin.up()
        text.connect(twin.root)
        other.connect(twin.root)
        until("the busy chat's turn starts again by itself", 120, lambda: any("HOLD-1" in a["new"] for a in MODEL.asked[asked:]))
        # A chat sense that lost its link offers what it isn't sure of again, under the same keys.
        again = [text.hear("chat-busy", "+15550100001", f"{m} one more thing") for m in first]
        check("offered again, all 50 are recognised", all(a["duplicate"] for a in again), again)
        for m in FOLLOW_UPS[50:]:
            ack = text.hear("chat-busy", "+15550100001", f"{m} one more thing")
            assert ack["accepted"] and not ack["duplicate"], (m, ack)
        say("ok:   50 more accepted after the restart")
        others(2)
    MODEL.gate.set()
    once_each("chat-busy", text, ["HOLD-1", *FOLLOW_UPS])
    for n in ("ASK-1", "ASK-2") if restart else ("ASK-1",):
        for sense, chat in ((other, "robin-chat"), (text, "chat-robin")):
            told = sum(n in t for t in sense.in_chat(chat))
            check(f"{n} on {sense.name} was answered once", told == 1, told)


def doctor():
    text, pal = Sense("imessage"), Agent("pal", True)
    twin.make(["imessage", "a2a"])
    twin.friend("Casey", "friend", imessage="+15550100001")
    pal.make(["a2a", "cli"])
    twin_did, pal_did = twin.did(), pal.did()
    ports = []
    for _ in range(2):
        s = socket.socket(); s.bind(("127.0.0.1", 0)); ports.append(s)
    ports = [(s.getsockname()[1], s.close())[0] for s in ports]
    twin.friend("Pal", "stranger", "agent", a2a=pal_did)
    pal.friend("Twin", "family", "agent", a2a=twin_did)
    pal.write("state/senses/a2a/peers.json", {"peers": [{"did": twin_did, "url": f"http://127.0.0.1:{ports[0]}/a2a"}]})
    others = [pal]
    try:
        twin.up()
        twin.a2a(ports[0])
        text.connect(twin.root)
        until("doctor is green before anything", 60, lambda: twin.doctor("a2a")["ok"])
        pal.up()
        pal.a2a(ports[1])

        chats = [f"HOLD-{n}" for n in range(1, 65)]
        for m in chats:
            text.hear("chat-" + m, "+15550100001", f"{m} start on this")
        until("64 turns run at once", 120, lambda: all(MODEL.saw(m) for m in chats))
        text.hear("chat-HOLD-1", "+15550100001", "FU-201 one more thing")
        ack = text.hear("chat-ASK-65", "+15550100001", "ASK-65 and this?")
        check("with every turn busy, a known person's message is still kept", ack["accepted"] and not ack["duplicate"], ack)
        pal.tell(twin_did, "hello while you are full")
        until("doctor says an agent it doesn't know was turned away", 60, lambda: re.search(r" [1-9]\d* messages from people it doesn't know refused", twin.doctor("a2a", False)["says"]))
        line = twin.doctor("a2a")
        check("a real overload is red as busy", not line["ok"] and line["code"] == "intake_busy", line)
        check("it says since when, how many turns run and how many chats wait", re.search(r"daemon busy for [^:]+: 64 turns running, 1 chats waiting, ", line["says"]), line)
        check("it names the longest turn and what is behind it", re.search(r"; \S+ running for [^(]+\(\d+ joined, \d+ waiting\)", line["says"]), line)
        check("it points at the running turns, not at sense-a2a", "check running turns" in line["fix"] and "fix what sense-a2a" not in line["fix"], line)
        time.sleep(15)
        check("it stays red while the overload lasts", twin.doctor("a2a")["code"] == "intake_busy")

        pal.kill()  # so nothing can knock again
        before = {k: len(v) for k, v in twin.journal().items()}
        MODEL.gate.set()
        until("doctor goes green by itself once turns end", 180, lambda: twin.doctor("a2a", False)["ok"])
        twin.doctor("a2a")
        check("no message came in between", before == {k: len(v) for k, v in twin.journal().items()})
        until("each of the 65 chats got its answer", 240, lambda: all(text.in_chat("chat-" + m) for m in [*chats, "ASK-65"]))
        for m in [*chats, "ASK-65"]:
            told = sum(m in MARK.findall(t) for t in text.in_chat("chat-" + m))
            assert told == 1, f"{m} was answered {told} times"
        say("ok:   each once, the one that waited for a turn included")

        twin.kill(twin.daemon)
        line = twin.doctor("a2a")
        check("a stopped daemon is red", not line["ok"] and line["code"] == "daemon_not_running", line)
        pal.up()
        pal.a2a(ports[1])
        pal.tell(twin_did, "hello while your daemon is down")
        def turned_away():
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{ports[0]}/health", timeout=10) as r:
                    health = json.load(r)
            except urllib.error.HTTPError as e:
                health = json.loads(e.read())
            return "host_unavailable" in json.dumps(health)
        until("sense-a2a turned it away because its host is unreachable", 90, turned_away)
        pal.kill()
        twin.friend("Pal", "friend", "agent", a2a=pal_did)
        twin.up()
        twin.linked()
        time.sleep(20)
        line = twin.doctor("a2a")
        check("an unreachable host stays red after it is back, since nothing got in yet", not line["ok"] and line["code"] == "sense_reports_error"
              and "host_unavailable" in line["says"] and "can't reach you" in line["says"], line)
        pal.up()
        pal.a2a(ports[1])
        pal.tell(twin_did, "hello again")
        until("and clears when a message gets in", 90, lambda: twin.doctor("a2a", False)["ok"])
        twin.kill(twin.sense)
        until("a sense that lost its link is red", 60, lambda: twin.doctor("a2a", False)["code"] == "sense_disconnected")
        twin.doctor("a2a")
    finally:
        for a in others:
            a.kill()


def long_turn():
    """With plenty of room, doctor still names a turn that has run long with messages behind it."""
    text = Sense("imessage")
    twin.make(["imessage"])
    twin.friend("Casey", "friend", imessage="+15550100001")
    twin.up()
    text.connect(twin.root)
    text.hear("chat-long", "+15550100001", "HOLD-1 start on this")
    until("the turn is running", 60, lambda: MODEL.saw("HOLD-1"))
    marks = FOLLOW_UPS[:20]
    for m in marks:
        text.hear("chat-long", "+15550100001", f"{m} one more thing")
    says = twin.doctor("imessage")["says"]
    check("a turn that just started isn't called long", "running for" not in says, says)
    time.sleep(620)
    says = twin.doctor("imessage")["says"]
    behind = re.search(r"\S+ running for ([^(]+) \((\d+) joined, (\d+) waiting\)", says)
    check("after 10 minutes it is named, with its age", behind, says)
    check("and the 20 messages behind it are counted", int(behind[2]) + int(behind[3]) == 20, says)
    MODEL.gate.set()
    once_each("chat-long", text, ["HOLD-1", *marks])


MODEL, twin = Model(), Agent("twin", False)
code = 1
try:
    {"crowded": lambda: crowd(False), "crowded-restart": lambda: crowd(True), "doctor": doctor, "long-turn": long_turn}[CASE]()
    say("PASS", CASE)
    code = 0
except Refused as e:
    say("REFUSED", CASE, e)
    code = 3
except Exception as e:
    say("FAILED", CASE, type(e).__name__, e)
finally:
    for a in MODEL.asked[-6:]:
        say("model request", a["n"], "heard", len(a["heard"]), "new", a["new"][:4], "of", len(a["new"]), json.dumps(a["last"][-700:]))
    twin.kill()
    for name in sorted(os.listdir(WORK)):
        if name.endswith(".log"):
            print(f"--- {name}\n" + open(os.path.join(WORK, name), errors="replace").read()[-5000:])
    sys.stdout.flush()
    os._exit(code)
