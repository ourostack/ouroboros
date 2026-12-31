"""Isolated binary consumer proof for #5441; fictional peers, owned child only."""

import ast
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time


def standins(source):
    """Reuse only the report's pinned fictional-peer definitions, not its runner."""
    names = {"say", "until", "WS", "http", "Twilio", "Model", "Sense", "Call"}
    peer = Path(source).read_text()
    # The pinned model leaves replies open. Finish only the greeting after its last
    # audio delta so the caller can echo the playback mark and release the inbound.
    done = "    def done(self, w, i, status, meta=None):"
    connected = '"[call connected]" in json.dumps(p)'
    assert peer.count(done) == peer.count(connected) == 1, "unexpected pinned peer"
    peer = peer.replace(
        done,
        '                if (meta or {}).get("ouro_response_id", "").startswith("open:"):\n'
        '                    self.done(w, i, "completed", meta)\n' + done,
    )
    # A quiet call keeps the same connection key even when the greeting changes its text.
    peer = peer.replace(
        connected,
        'p.get("conversation_id") == self.sid and '
        'p.get("idempotency_key") == f"voice:connected:{self.sid}"',
    )
    tree = ast.parse(peer)
    nodes = [
        node for node in tree.body
        if isinstance(node, (ast.Import, ast.ImportFrom))
        or isinstance(node, (ast.FunctionDef, ast.ClassDef)) and node.name in names
    ]
    ns = {
        "AUTH": "made-up-auth-token",
        "PUB": "https://voice.example.test",
        "PACED": False,
        "out": threading.Lock(),
        "hangups": {},
        "walls": {},
        "twilio_calls": __import__("collections").Counter(),
    }
    exec(compile(ast.Module(body=nodes, type_ignores=[]), source, "exec"), ns)
    ns["Call"].talk = lambda self: None
    return ns


def run(binary, original):
    ns = standins(original)
    until, Call = ns["until"], ns["Call"]
    assert {a[4][0] for a in socket.getaddrinfo("apis.twilio.com", 80, socket.AF_INET)} == {"127.0.0.1"}
    server = ns["ThreadingHTTPServer"](("127.0.0.1", 80), ns["Twilio"])
    server.daemon_threads = True
    server_thread = threading.Thread(target=server.serve_forever)
    sense = None
    owned_pid = None
    completed = 0
    try:
        data = Path(binary).read_bytes()
        endpoint = b"https://api.twilio.com"
        # Match the report's substitution: the unchanged suffix also covers Rust's
        # optimized copies of pieces of the built-in address.
        local = b"http://apis.twilio.com"
        assert len(endpoint) == len(local)
        assert data.count(endpoint) > 0, "the release's Twilio endpoint was not found"
        print(json.dumps({"binary": Path(binary).name,
                          "original_sha256": hashlib.sha256(data).hexdigest(),
                          "substitution": "only Twilio's built-in address to loopback"}), flush=True)
        server_thread.start()
        with tempfile.TemporaryDirectory(prefix="voice-5441-consumer-") as directory:
            subject = Path(directory) / "sense-voice"
            subject.write_bytes(data.replace(endpoint, local))
            subject.chmod(0o700)
            sense = ns["Sense"](str(subject), 0)
            owned_pid = sense.p.pid
            assert until(lambda: sense.said_hello, 10), sense.errs()
            health = json.loads(ns["http"](sense.port, "GET", "/health").split("\r\n\r\n", 1)[1])
            assert health.get("ok"), {"health": health, "stderr": sense.errs()}
            # Worker on #5441, 2026-12-30: six independent calls and twelve 5 ms
            # pauses per call repeat the original failure while staying under a minute.
            for trial in range(6):
                call = Call(sense)
                try:
                    model = call.m
                    sessions = len(sense.m.sessions)
                    time.sleep(0.1)
                    assert call.live and model.open, "uninterrupted control disconnected"
                    for _ in range(12):
                        assert sense.p.poll() is None, "owned subject exited"
                        os.kill(owned_pid, signal.SIGSTOP)
                        time.sleep(0.005)
                        os.kill(owned_pid, signal.SIGCONT)
                        time.sleep(0.02)
                        assert call.live, f"call dropped after pause, trial {trial}"
                        assert model.open, f"model closed after pause, trial {trial}"
                        assert len(sense.m.sessions) == sessions, "model reconnected"
                    before = model.audio
                    assert call.w.send({"event": "media", "streamSid": "MZ1",
                                        "media": {"payload": base64.b64encode(b"\xff" * 160).decode()}})
                    assert until(lambda: model.audio > before, 5), "caller audio did not reach original model"
                    started = time.perf_counter()
                    request = call.outbound(f"released-{trial}", "This is a fictional test.")
                    assert until(lambda: request in sense.answers, 5), "no outbound answer"
                    assert "error" not in sense.answers[request], sense.answers[request]
                    assert until(lambda: call.last("media") > started, 5), "model audio did not reach caller"
                    assert len(sense.m.sessions) == sessions and model.open
                    assert call.w.send(b"", 8)
                    assert until(lambda: not call.live and not model.open, 5), "real closure did not end both legs"
                    assert until(lambda: any(call.sid in line and "call_ended" in line
                                             and "stream_closed" in line
                                             for line in sense.errs().splitlines()), 5), "missing true-close outcome"
                    completed += 1
                finally:
                    call.live = False
                    call.w.s.close()
            print(json.dumps({"result": "pass", "calls": completed,
                              "pauses": completed * 12,
                              "uninterrupted_controls": completed,
                              "model_reconnections": 0,
                              "post_pause_audio": "both directions on the original connection",
                              "true_closures": completed}), flush=True)
    finally:
        try:
            if sense is not None:
                if sense.p.poll() is None:
                    # This handle came from Sense's Popen in this invocation, never a PID lookup.
                    os.kill(owned_pid, signal.SIGCONT)
                    sense.p.terminate()
                    try:
                        sense.p.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        sense.p.kill()
                        sense.p.wait(timeout=5)
                assert sense.p.poll() is not None
                sense.p.stdin.close()
                sense.p.stdout.close()
                sense.err.close()
                sense.m.s.close()
                print(json.dumps({"owned_subject_reaped": True}), flush=True)
        finally:
            if server_thread.is_alive():
                server.shutdown()
            server.server_close()
            if server_thread.ident is not None:
                server_thread.join(timeout=5)
                assert not server_thread.is_alive()


if __name__ == "__main__":
    run(sys.argv[1], sys.argv[2])
