"""Exercise the installed daemon and A2A sense in two private Linux homes, over loopback only."""

import hashlib
import http.client
import http.server
import json
import platform
import shutil
import socket
import struct
import subprocess
import tarfile
import tempfile
import threading
import time
import zlib
from contextlib import ExitStack
from pathlib import Path


def released_peer(root):
    """Use a release from before file delivery, with its own HTTP cap and relay sender list."""
    # GitHub release v2-2.0.18, checked against its SHA256SUMS.txt before pinning.
    digests = {
        "x86_64": "a645b68daafcd1ff0782ee6b66c7fab3c66e3d2fde34a4a99d8601b23f14aee8",
        "aarch64": "77f7ca63575cee83c35392ba40541fdc8d471e1f9e052c108d5048c4b1359598",
    }
    arch = platform.machine()
    if arch not in digests:
        raise RuntimeError(f"No pinned v2-2.0.18 Linux release for {arch}")
    stem = f"ouro-v2-v2-2.0.18-{arch}-unknown-linux-gnu"
    archive = root / f"{stem}.tar.gz"
    url = f"https://github.com/ourostack/ouroboros/releases/download/v2-2.0.18/{archive.name}"
    subprocess.run(["curl", "--disable", "--proto", "=https", "--proto-redir", "=https", "-fsSL",
                    "--retry", "3", "-o", archive, url], check=True, timeout=120)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != digests[arch]:
        raise AssertionError("v2-2.0.18 archive does not match the pinned release checksum")
    dest = root / "released"
    dest.mkdir()
    with tarfile.open(archive, "r:gz") as package:
        for name in ("ouro-v2", "sense-a2a"):
            member = package.getmember(f"{stem}/{name}")
            if not member.isfile():
                raise AssertionError(f"{name} is not a regular release file")
            path = dest / name
            with package.extractfile(member) as source, path.open("xb") as output:
                shutil.copyfileobj(source, output)
            path.chmod(0o700)
    return dest


def picture():
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
    pixels = chunk(b"IDAT", zlib.compress(b"\0\xff\x80\0")) + chunk(b"IEND", b"")
    start = b"\x89PNG\r\n\x1a\n" + header
    padding = b"Note\0".ljust(380 * 1024 - len(start) - len(pixels) - 12, b"x")
    return start + chunk(b"tEXt", padding) + pixels


def wait_for(what, read):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        result = read()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {what}")


class Relay(http.server.BaseHTTPRequestHandler):
    """In-memory friends-relay stand-in. Sink synthetic replies so the two echo models never loop."""

    def log_message(self, *args):
        pass

    def reply(self, data, status=200):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(data).encode())

    def do_PUT(self):
        did = self.path.split("/")[2]
        body = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.allowed[did] = json.loads(body)["senders"]
        self.reply({"ok": True})

    def do_GET(self):
        self.reply({"messages": self.server.inbox.get(self.path.split("/")[2], [])})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/reply":
            self.reply({"jsonrpc": "2.0", "id": json.loads(body)["id"], "result": {"status": {"state": "submitted"}}})
            return
        did = self.path.split("/")[2]
        if "/ack/" in self.path:
            self.server.inbox[did] = []
            self.reply({"acked": True})
            return
        digest = hashlib.sha256(self.headers["Authorization"].removeprefix("Bearer ").encode()).hexdigest()
        if digest not in self.server.allowed.get(did, []):
            self.reply({"error": "bad_send_credential"}, 403)
        elif len(body) > 1024 * 1024:
            self.reply({"error": "payload_too_large"}, 413)
        else:
            self.server.submissions += 1
            self.server.inbox[did] = [{"queueId": "q1", "message": json.loads(body)}]
            self.reply({"taskId": "q1", "state": "submitted"}, 202)


def run(stack, home, *args):
    child = stack.enter_context(subprocess.Popen(args, cwd=home, env={"HOME": str(home), "PATH": ""},
                                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL))
    stack.callback(child.kill)
    return child


class Agent:
    def __init__(self, root, installed, name):
        self.home = root / name
        self.state = self.home / f"{name}.ouro/state"
        self.name = name
        self.sense = self.home / "bin/sense-a2a"
        self.sense.parent.mkdir(parents=True)
        for binary in ("ouro-v2", "sense-a2a"):
            shutil.copy(installed / binary, self.home / "bin")
            version = subprocess.check_output([self.home / "bin" / binary, "--version"], cwd=self.home,
                                              env={"HOME": str(self.home), "PATH": ""}, text=True, timeout=10)
            print(f"A2A installed pair: {self.name}: {version.strip()}")
        self.key = ["--identity-id", name, "--plaintext-key-dir", self.home / "keys"]
        result = subprocess.check_output([self.sense, "identity", "--json", *self.key], cwd=self.home,
                                         env={"HOME": str(self.home), "PATH": ""}, timeout=10)
        self.did = json.loads(result)["did"]
        self.peers = self.home / "peers.json"

    def start(self, stack, relay, peer, address):
        bundle = self.state.parent
        (bundle / "psyche").mkdir(parents=True)
        (bundle / "psyche/SOUL.md").write_text("I answer.")
        lane = {"provider": "synthetic", "model": "synthetic-1"}
        agent = {"name": self.name, "desk": False, "outward": lane, "inner": lane,
                 "senses": {"cli": {"enabled": True}, "a2a": {"enabled": True}}}
        (bundle / "agent.json").write_text(json.dumps(agent))
        self.peers.write_text(json.dumps({"relay": relay, "peers": [{"did": peer.did, "url": address}]}))
        daemon = run(stack, self.home, self.home / "bin/ouro-v2", "up", "--synthetic", "--foreground",
                     "--bundle", bundle, "--sense-socket", "test.sock")
        token = self.state / "sense-tokens/a2a.token"
        def started():
            if daemon.poll() is not None:
                raise AssertionError("daemon exited during startup")
            return token.exists() and (self.state / "daemon.json").exists()

        wait_for("daemon and sense token", started)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.addr = f"127.0.0.1:{sock.getsockname()[1]}"
        sense = run(stack, self.home, self.sense, "--agent-name", self.name, *self.key, "--listen", self.addr,
                    "--sense-socket", "test.sock", "--token-file", token, "--seen-dir", "seen",
                    "--peers-file", self.peers, "--public-url", f"http://{self.addr}/")

        def ready():
            if sense.poll() is not None:
                raise AssertionError("A2A exited during startup")
            conn = http.client.HTTPConnection(self.addr, timeout=2)
            try:
                conn.request("GET", "/.well-known/agent-card.json")
                card = json.load(conn.getresponse())
                return card["did"] == self.did and card["metadata"]["ouro"]["daemonAnswers"]
            except ConnectionRefusedError:
                return False
            finally:
                conn.close()

        wait_for("connected A2A sense", ready)

    def send(self, peer, caption, data):
        path = self.home / "pixel.png"
        path.write_bytes(data)
        args = {"sense": "a2a", "conversation_id": peer.did, "text": caption, "attachments": [{"path": str(path)}]}
        desc = json.loads((self.state / "daemon.json").read_text())
        conn = http.client.HTTPConnection(desc["addr"], timeout=45)
        try:
            conn.request("POST", f"/v1/conversations/{caption}/messages",
                         json.dumps({"message": "/tool send_message " + json.dumps(args), "trust": "family"}),
                         {"Authorization": "Bearer " + desc["token"], "Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 200:
                raise AssertionError(f"synthetic turn returned {response.status}")
            response.read()
        finally:
            conn.close()
        history = json.loads((self.state / f"sessions/{caption}.history.json").read_text())
        [result] = [block for msg in history for block in msg["content"] if block["type"] == "tool_result"]
        return result

    def turns(self, caption):
        return [msg["content"] for path in (self.state / "sessions").glob("*.history.json")
                for msg in json.loads(path.read_text()) if msg["role"] == "user"
                and any(caption in block.get("text", "") for block in msg["content"])]


def check_file_delivery(test, installed, root):
    image = picture()
    digest = hashlib.sha256(image).hexdigest()
    for legacy in (False, True):
        with tempfile.TemporaryDirectory(dir=root) as tmp, ExitStack() as stack:
            receiving_install = released_peer(Path(tmp)) if legacy else installed
            server = stack.enter_context(http.server.HTTPServer(("127.0.0.1", 0), Relay))
            server.inbox, server.allowed = {}, {}
            server.submissions = 0
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            stack.callback(thread.join)
            stack.callback(server.shutdown)
            relay = f"http://127.0.0.1:{server.server_port}"
            alice = Agent(Path(tmp), installed, "alice")
            bob = Agent(Path(tmp), receiving_install, "bob")
            bob.start(stack, relay, alice, relay + "/reply")
            alice.start(stack, relay, bob, f"http://{bob.addr}/")
            wait_for("receiver's relay credentials", lambda: bob.did in server.allowed)
            test.assertEqual(len(server.allowed[bob.did]), 1 if legacy else 2)
            for route in ("direct", "relay"):
                if route == "relay":
                    alice.peers.write_text(json.dumps({"relay": relay, "peers": [{"did": bob.did}]}))
                caption = f"picture-{route}"
                result = alice.send(bob, caption, image)
                test.assertFalse(result["is_error"], result["content"])
                receipt = json.loads(result["content"])
                test.assertIn(f"{route}:", receipt["message_id"])
                [content] = wait_for(caption, lambda: bob.turns(caption))
                media = [block["handle"] for block in content if block["type"] == "media"]
                if legacy:
                    test.assertEqual(media, [])
                    test.assertEqual(receipt["attachments"], [])
                    test.assertIn("text", receipt["attachment_error"])
                else:
                    test.assertEqual(media, ["session-media:" + digest])
                    test.assertEqual(receipt["attachments"][0]["sha256"], digest)
                    test.assertEqual((bob.state / "session-media" / digest).read_bytes(), image)
                print(f"A2A installed pair: {route}, 380 KiB PNG: " +
                      ("v2-2.0.18 got the caption and sender saw the warning" if legacy else "turn image matches"))
                wait_for("relay acknowledgment", lambda: not server.inbox.get(bob.did))
                expected = 1 if route == "direct" else 2
                wait_for("receiver intake", lambda: len(list((bob.home / "seen").glob("*.json"))) == expected)
                before = set((bob.home / "seen").glob("*.json"))
                test.assertEqual(server.submissions, expected - 1)
                refused = alice.send(bob, f"oversized-{route}", image.ljust(512 * 1024 + 1, b"x"))
                test.assertTrue(refused["is_error"])
                test.assertIn("512 KiB", refused["content"])
                test.assertFalse(bob.turns(f"oversized-{route}"))
                test.assertEqual(server.submissions, expected - 1)
                test.assertEqual(set((bob.home / "seen").glob("*.json")), before)
                print(f"A2A installed pair: {route}, oversized file refused with limit; no caption")
