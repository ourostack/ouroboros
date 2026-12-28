"""Measure the public stdio tools; the fixture supplies only a fresh bundle and fake provider."""
import itertools
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import threading
import time
from contextlib import ExitStack

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "engine/tools/lived-in"))
import run_lived_in as fixture

bin_dir, tag, revision = sys.argv[1:]
binary = Path(bin_dir) / "ouro-v2"
started = time.monotonic()
ids = itertools.count(1)


def record(step, **data):
    print(json.dumps(dict(step=step, tag=tag, elapsed=round(time.monotonic()-started, 3), **data)))


def identity(process):
    exe = Path(f"/proc/{process.pid}/exe")
    assert exe.resolve() == binary and fixture.sha256_file(exe) == digest
    return dict(pid=process.pid, sha256=digest)


def send(proc, method, params, request=None):
    frame = dict(jsonrpc="2.0", method=method, params=params)
    if request is not None:
        frame["id"] = request
    proc.stdin.write((json.dumps(frame) + "\n").encode())
    proc.stdin.flush()


def receive(proc, request):
    # Evaluation bound, 2026-12-28: a local scripted call should return in seconds.
    assert select.select([proc.stdout], [], [], 20)[0], "No MCP reply"
    frame = json.loads(proc.stdout.readline())
    assert frame.get("id") == request and "result" in frame, (request, frame.get("id"))
    return frame["result"]


def caller(world, stack):
    proc = stack.enter_context(subprocess.Popen(
        [binary, "mcp-serve", "--bundle", world.bundle], env=world.env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0))
    stack.callback(proc.stdin.close)
    request = next(ids)
    send(proc, "initialize", dict(protocolVersion="2025-11-25", capabilities={},
                                 clientInfo=dict(name="synthetic", version="1")), request)
    receive(proc, request)
    send(proc, "notifications/initialized", {})
    return proc


def call(proc, name, **args):
    request = next(ids)
    send(proc, "tools/call", dict(name=name, arguments=args), request)
    response = receive(proc, request)
    assert not response.get("isError"), name
    return response


def text(response):
    return "\n".join(item["text"] for item in response["content"] if item["type"] == "text")


def trial(case, late, newer_first):
    with fixture.World(case, fixture.Context(Path(bin_dir))) as world, ExitStack() as stack:
        world.set_agent_setting("autoUpdate", False)
        world.start_daemon()
        a, b = caller(world, stack), caller(world, stack)
        record("live", case=case, daemon=identity(world.daemon), a=identity(a), b=identity(b))
        gate = threading.Event()
        world.model.default = fixture.Reply(hold=gate, text=late)
        request = next(ids)
        send(a, "tools/call", dict(name="send_message", arguments={"message": "Is the blue room free?"}), request)
        try:
            assert fixture.wait_until(lambda: world.model.requests, 10)
            time.sleep(0.5)
            assert not world.model.requests[0].answered and not select.select([a.stdout], [], [], 0)[0]
            send(a, "notifications/cancelled", dict(requestId=request, reason="client deadline"))
            time.sleep(0.4)
        finally:
            gate.set()
        key, = [k for k in world.turn_keys() if k.startswith("mcp-v1:")]
        assert world.wait_turn_settled(key)
        assert not select.select([a.stdout], [], [], 0.5)[0], "cancelled reply reached client"
        record("cancelled", case=case, turn=world.turn(key))
        newer = "The green room is booked."
        seen = []

        def observe(who, tool, **args):
            result = call(a if who == "A" else b, tool, **args)
            seen.append((who, tool, result))
            record("response", case=case, caller=who, tool=tool, result=result)
            return result

        def other():
            observe("B", "catchup")
            observe("B", "check_response")

        def normal():
            world.model.default = fixture.Reply(text=newer)
            response = observe("A", "send_message", message="And the green room?")
            assert text(response) == newer
            return observe("A", "catchup")

        other()
        first = observe("A", "catchup")
        repeat = observe("A", "catchup")
        if newer_first:
            preview = normal()
            other()
        collection = observe("A", "check_response")
        empty = observe("A", "check_response")
        if not newer_first:
            preview = normal()
        other()
        pending = [first, repeat]
        notices = [text(r).count("Call check_response") for who, _, r in seen if who == "A"]
        summaries = [r["structuredContent"]["recentSessions"][0] for r in pending]
        observed = dict(
            notice_once=notices[0] == 1 and sum(notices) == 1,
            pending_text_hidden=all("blue room" not in text(r) for r in pending),
            pending_data_hidden=all(s["last_message"] == "" and s["message_count"] == 2
                                    and "blue room" not in json.dumps(s) for s in summaries),
            collected_once=text(collection) == late and collection["structuredContent"]["messages"] == [late]
                           and empty["structuredContent"]["messages"] == [] and text(empty) == "no pending messages",
            other_isolated=all("room" not in json.dumps(r) and "Call check_response" not in text(r)
                               and r["structuredContent"]["recentSessions" if name == "catchup" else "messages"] == []
                               for who, name, r in seen if who == "B"),
            newer_visible=newer in text(preview) and preview["structuredContent"]["recentSessions"][0]["last_message"] == newer,
            model_calls=len(world.model.requests))
        record("observed", case=case, newer_before_collection=newer_first, **observed)


# An inherited sysfs mount still lists the host's devices after unshare --net.
interfaces = [name for _, name in socket.if_nameindex()]
namespace = os.stat("/proc/self/ns/net").st_ino
routes = subprocess.check_output(["ip", "route", "show", "default"], text=True)
record("isolation", uid=os.geteuid(), interfaces=interfaces, namespace=namespace,
       inherited_sysfs_count=len(os.listdir("/sys/class/net")), default_route=bool(routes))
assert os.geteuid() != 0
assert namespace != int(os.environ["RUNNER_NETNS"])
assert interfaces == ["lo"] and not routes
assert [row.split(":")[0].strip() for row in Path("/proc/net/dev").read_text().splitlines()[2:]] == ["lo"]
digest = fixture.sha256_file(binary)
version = subprocess.check_output([binary, "--version"], text=True).strip()
record("identity", version=version, binary=digest, interfaces=interfaces,
       boot=Path("/proc/sys/kernel/random/boot_id").read_text().strip())
assert tag in version and revision in version
for case, answer, intervening in [
    ("first", "The blue room is free.", False),
    ("repeat", "The blue room is free.", False),
    ("long", "The blue room is free. " + "Details. " * 20, False),
    ("intervening", "The blue room is free.", True),
]:
    trial(case, answer, intervening)
record("finished")
