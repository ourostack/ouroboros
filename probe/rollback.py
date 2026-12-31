"""Real daemons, made-up agents, a stub peer on loopback. Nothing leaves this machine.

rollback.py <new bin dir> <old bin dir> <work dir> <scenario>
"""
import collections, http.server, json, os, sqlite3, subprocess, sys, threading, time, urllib.request, urllib.error

NEW, OLD, WORK, CASE = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2]), os.path.abspath(sys.argv[3]), sys.argv[4]
os.makedirs(WORK)
HOME = os.path.join(WORK, "home")
ROOT = os.path.join(HOME, "twin.ouro")
START = time.time()


def say(*a):
    print(f"[{time.time() - START:7.1f}s]", *a, flush=True)


class Peer:
    def __init__(self):
        self.posts, self.busy, self.took = [], True, collections.Counter()
        peer = self

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_GET(self):
                self.send_response(404); self.end_headers()

            def do_POST(self):
                req = json.loads(self.rfile.read(int(self.headers["content-length"])))
                rid = req["id"]
                peer.posts.append((time.time(), rid))
                if peer.busy:
                    status, body = 429, {"jsonrpc": "2.0", "id": rid, "error": {"code": -32002, "message": "host backpressure"}}
                    body["error"]["code"] = BACKPRESSURE
                else:
                    peer.took[rid] += 1
                    status, body = 200, {"jsonrpc": "2.0", "id": rid, "result": {"kind": "task", "status": {"state": "submitted"}}}
                say("peer got", rid[:24], "->", status)
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.url = f"http://127.0.0.1:{self.server.server_port}/a2a"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()


BACKPRESSURE = int(os.environ["BACKPRESSURE"])
ENV = {**os.environ, "HOME": HOME}


def write(path, text):
    path = os.path.join(ROOT, path)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(text)


class Agent:
    procs = ()

    def up(self, bins):
        say("starting", bins)
        log = open(os.path.join(WORK, "daemon.log"), "a")
        d = subprocess.Popen([bins + "/ouro-v2", "up", "--foreground", "--synthetic", "--bundle", ROOT], env=ENV,
                             stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.procs = [d]
        for _ in range(300):
            try:
                self.desc = json.load(open(self.descriptor()))
                if self.desc["pid"] == d.pid and self.call("GET", "/v1/health")[0] == 200:
                    break
            except (OSError, ValueError, KeyError, TypeError):
                pass
            assert d.poll() is None, "daemon exited"
            time.sleep(0.2)
        else:
            raise AssertionError("daemon never answered")
        slog = open(os.path.join(WORK, "sense.log"), "a")
        s = subprocess.Popen([bins + "/sense-a2a", "--sense-socket", ROOT + "/state/sense.sock", "--token-file",
                              ROOT + "/state/sense-tokens/a2a.token", "--agent-name", "twin", "--listen", "127.0.0.1:0",
                              "--public-url", "http://127.0.0.1:9", "--seen-dir", ROOT + "/state/senses/a2a/seen",
                              "--plaintext-key-dir", HOME + "/keys"], env=ENV, stdin=subprocess.DEVNULL, stdout=slog, stderr=slog)
        self.procs.append(s)
        for _ in range(300):
            senses = self.call("GET", "/v1/senses")[1].get("senses", [])
            if any(x["id"] == "a2a" and x.get("connected") for x in senses):
                return say("a2a connected")
            assert s.poll() is None, "sense exited: see sense.log"
            time.sleep(0.2)
        raise AssertionError(f"sense never connected: {senses}")

    def descriptor(self):
        for at in ("state/daemon.json", "state/ouro-daemon.json"):
            if os.path.exists(os.path.join(ROOT, at)):
                return os.path.join(ROOT, at)
        raise OSError("no descriptor yet")

    def down(self, hard=False):
        say("stopping", "hard" if hard else "")
        for p in reversed(self.procs):
            p.kill() if hard else p.terminate()
        for p in self.procs:
            try:
                p.wait(40)
            except subprocess.TimeoutExpired:
                p.kill(); p.wait()

    def call(self, verb, path, body=None):
        base = self.desc.get("base_url") or f"http://{self.desc['addr']}"
        r = urllib.request.Request(base + path, method=verb, data=json.dumps(body).encode() if body is not None else None,
                                   headers={"authorization": "Bearer " + self.desc["token"], "content-type": "application/json"})
        try:
            with urllib.request.urlopen(r, timeout=120) as a:
                return a.status, json.load(a)
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def tool(self, text):
        ask = json.dumps({"sense": "a2a", "conversation_id": DID, "text": text})
        return self.call("POST", "/v1/conversations/desk/messages", {"message": "/tool send_message " + ask, "trust": "family"})


def db(sql):
    c = sqlite3.connect(f"file:{ROOT}/state/ouro.db?mode=ro", uri=True, timeout=30)
    c.row_factory = sqlite3.Row
    try:
        return [dict(r) for r in c.execute(sql)]
    finally:
        c.close()


def sends():
    return db("SELECT idempotency_key k, status, attempts, receipt IS NOT NULL got FROM side_effect_journal WHERE action='sense.outbound'")


def notice_turns():
    return db("SELECT i.idempotency_key k, t.status, t.attempts FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key=i.idempotency_key "
              "WHERE i.idempotency_key LIKE '%peer-undelivered-%'")


def notices():
    return db("SELECT id, json_extract(body,'$.status') status, json_extract(body,'$.enabled') enabled, json_extract(body,'$.last_run_ms') ran, "
              "json_extract(body,'$.next_run_ms') due, json_extract(body,'$.prompt') prompt FROM scheduled_tasks WHERE id LIKE 'peer-undelivered-%'")


def told_once(outcome):
    turns, told = notice_turns(), notices()
    assert [t["attempts"] for t in turns] == [1], f"the notice ran other than once: {turns}"
    assert len(told) == 1, told
    for part in (outcome, json.dumps("hello from the message that waits"), "You sent it from session `desk`."):
        assert part in told[0]["prompt"], f"{part!r} is not in {told[0]['prompt']!r}"


def nothing_after(due):
    # A second for a try that left just before the deadline.
    late = [round(at - due, 1) for at, _ in PEER.posts if at > due + 1]
    assert not late, f"sent again after the deadline: {late}"


def until(what, seconds, look):
    end = time.time() + seconds
    while time.time() < end:
        if look():
            return say("ok:", what)
        time.sleep(1)
    raise AssertionError("never: " + what)


def state(where):
    say(where, "| posts", len(PEER.posts), "taken", dict(PEER.took), "| sends", sends(), "| notices", notices(), "| notice turns", notice_turns())


PEER = Peer()
made = subprocess.run([NEW + "/sense-a2a", "identity", "--agent-name", "peer", "--plaintext-key-dir", WORK + "/peerkeys", "--json"],
                      env={**os.environ, "HOME": WORK + "/peerhome"}, capture_output=True, text=True)
DID = json.loads(made.stdout)["did"]
write("agent.json", json.dumps({"name": "twin", "outward": {"provider": "synthetic", "model": "s"}, "inner": {"provider": "synthetic", "model": "s"},
                                "desk": False, "sync": {"enabled": False}, "senses": {"a2a": {"enabled": True}, "cli": {"enabled": True}}}))
write("psyche/SOUL.md", "Helpful.")
write(".gitignore", "state/\n")
write("friends/biscuit.json", json.dumps({"id": "biscuit", "name": "Biscuit", "kind": "agent", "trustLevel": "family",
                                          "externalIds": [{"provider": "a2a", "externalId": DID}]}))
write("state/senses/a2a/peers.json", json.dumps({"peers": [{"did": DID, "url": PEER.url}]}))
a = Agent()
try:
    if CASE == "arrives":
        # Refused twice, killed while waiting, then taken: once, with nobody acting.
        a.up(NEW)
        status, said = a.tool("hello from the first message")
        say(status, json.dumps(said)[:700])
        assert "queued" in json.dumps(said)
        until("the peer has refused it twice", 90, lambda: len(PEER.posts) >= 2)
        # Until the second refusal is saved, a kill leaves it unknown whether it arrived.
        time.sleep(1)
        assert len(PEER.posts) == 2 and sends()[0]["status"] == "attempted"
        a.down(hard=True)
        a.up(NEW)
        until("still trying after the restart", 120, lambda: len(PEER.posts) >= 3)
        PEER.busy = False
        until("it arrives", 120, lambda: PEER.took)
        time.sleep(60)
        state("end")
        assert list(PEER.took.values()) == [1], PEER.took
        assert [s["got"] for s in sends()] == [1]
        assert not notice_turns() and all(n["status"] == "cancelled" for n in notices())
    elif CASE in ("rollback", "rollback-return", "gives-up"):
        a.up(NEW)
        status, said = a.tool("hello from the message that waits")
        assert "queued" in json.dumps(said), said
        until("the peer has refused it twice", 90, lambda: len(PEER.posts) >= 2)
        due = notices()[0]["due"] / 1000
        old = PEER.posts[0][1]
        assert {k for _, k in PEER.posts} == {old}, PEER.posts
        if CASE != "gives-up":
            a.down()
            sent = len(PEER.posts)
            PEER.busy = False  # any resend would now arrive, and count
            state("before the old release")
            a.up(OLD)
            if CASE == "rollback-return":
                time.sleep(120)
                state("under the old release")
                assert len(PEER.posts) == sent, "the old release sent it again"
                a.down()
                a.up(NEW)
                # Back before the deadline, with its refusal still on record: it goes out, once.
                until("it arrives", 120, lambda: PEER.took)
                time.sleep(max(0, due - time.time()) + 90)
                state("after the deadline")
                assert list(PEER.took.values()) == [1] and len(PEER.posts) == sent + 1, PEER.took
                assert not notice_turns(), notice_turns()
                say("PASS", CASE)
                raise SystemExit(0)
        left = max(0, due - time.time())
        say("deadline in", round(left))
        until("the agent is told privately, once", left + 240, lambda: any(t["status"] == "completed" for t in notice_turns()))
        time.sleep(90)
        state("after the deadline")
        told_once("was not delivered")
        nothing_after(due)
        if CASE != "gives-up":
            assert len(PEER.posts) == sent and not PEER.took, "it was sent again without a refusal"
        if CASE == "rollback":
            a.down()
            a.up(NEW)
            time.sleep(120)
            state("back on the new build")
            assert len(PEER.posts) == sent and not PEER.took, "it was sent again on return"
            told_once("was not delivered")
            nothing_after(due)
        # The chat is still usable afterwards.
        PEER.busy = False
        before = sum(PEER.took.values())
        a.tool("a new message after all that")
        until("a new message still goes out", 60, lambda: sum(PEER.took.values()) == before + 1)
        time.sleep(90)
        state("end")
        assert PEER.posts[-1][1] != old and old not in PEER.took, "the first message arrived after its deadline"
        assert sorted(PEER.took.values()) == [1], PEER.took
        told_once("was not delivered")
    elif CASE == "upgrade":
        # The old release drops it as unknown. The new build must not send it on a guess.
        a.up(OLD)
        say(a.tool("hello from the old release"))
        sent = len(PEER.posts)
        state("old")
        assert sent == 1 and not PEER.took, f"wanted one busy refusal before the update: {PEER.posts}"
        a.down()
        PEER.busy = False
        a.up(NEW)
        time.sleep(180)
        state("new")
        assert len(PEER.posts) == sent and not PEER.took
        a.tool("a new message after the update")
        until("a new message goes out", 60, lambda: sum(PEER.took.values()) == 1)
    else:
        raise SystemExit("unknown case")
    say("PASS", CASE)
finally:
    try:
        state("final")
    except Exception as e:
        say("no state:", e)
    a.down()
    for name in ("daemon.log", "sense.log"):
        path = os.path.join(WORK, name)
        if os.path.exists(path):
            print(f"--- {name}\n" + open(path).read()[-6000:])
