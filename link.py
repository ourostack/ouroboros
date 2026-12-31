"""A released ouro-v2 whose sense reconnects in the middle of a turn: which connection gets the answer, and how often?"""
import json, os, pathlib, socket, subprocess, sys, tempfile, threading, time
sys.path.insert(0, str(pathlib.Path(__file__).parent/'engine/tools/lived-in'))
import run_lived_in as L
rel = pathlib.Path(sys.argv[1]).resolve()
print('===', subprocess.run([rel/'ouro-v2', '--version'], capture_output=True, text=True).stdout.strip(), flush=True)
SAM = L.FRIEND_HANDLE
w = L.World('L', L.Context(rel)).__enter__()
N = 160
goes = [threading.Event() for _ in range(N)]
for i in range(N): w.model.add_rule(f'gate{i}', L.when_user_says(f'gate {i:03d}?'), L.Reply(text=f'Gate {i:03d} opens at nine.', hold=goes[i], hold_s=100))
w.start_daemon(); p = w.daemon; sock = str(w.state/'sense.sock'); tok = w.state/'sense-tokens/imessage.token'
def wait(what, f, t=90):
    end = time.time()+t
    while time.time() < end and p.poll() is None:
        r = f()
        if r: return r
        time.sleep(.05)
    print('TIMED OUT:', what, 'daemon', p.poll()); print(w.log_tail('ouro-v2', 40)); print(sent, len(w.model.requests)); raise SystemExit(1)
sent, start = [], time.time()
class Link:
    def __init__(self, name):
        self.name, self.acks, self.closed, self.dead, self.replaced = name, {}, None, False, False
        self.s = socket.socket(socket.AF_UNIX); self.s.connect(sock); self.f = self.s.makefile('r')
        self.put({"id": 0, "method": "sense.handshake", "params": {"sense_id": "imessage", "protocol_version": "1.0", "capabilities": {}, "max_inflight": 8, "token": tok.read_text().strip()}})
        said = json.loads(self.f.readline())
        if said.get('error'): print(name, 'handshake', said['error'], flush=True)
        threading.Thread(target=self.read, daemon=True).start()
        self.put({"method": "sense.health", "params": {"status": "running"}})
    def put(self, o): self.s.sendall((json.dumps({"jsonrpc": "2.0", **o})+'\n').encode())
    def read(self):
        try:
            for l in self.f:
                m = json.loads(l)
                if self.dead:
                    t = m.get('params', {}).get('text', '')
                    if m.get('method') == 'sense.outbound' and t.startswith('Gate '): dead[int(t[5:8])] = 'after the new one was up' if self.replaced else 'before the new one was up'
                    continue
                if m.get('method') == 'sense.outbound':
                    sent.append((round(time.time()-start, 1), self.name, m['params'].get('text', '')[:90]))
                    self.put({"id": m['id'], "result": {"external_message_id": f"out-{len(sent)}", "delivered_at": int(time.time()*1000)}})
                elif 'id' in m and 'method' in m: self.put({"id": m['id'], "result": {}})
                elif 'id' in m: self.acks[m['id']] = m
        except OSError: pass
        self.closed = round(time.time()-start, 1)
    def say(self, i, text):
        self.put({"id": i, "method": "sense.inbound", "params": {"idempotency_key": f"m{i}", "transport": "imessage", "conversation_id": "sam", "sender_external_id": SAM, "sent_at": int(time.time()*1000),
            "transport_meta": {"message_id": f"m{i}", "is_group": False, "participants": [SAM]}, "content_blocks": [{"kind": "text", "text": text}], "attachments": []}})
        a = wait('ack', lambda: self.acks.get(i))
        if a.get('error'): print(self.name, 'message', i, a['error'], flush=True)
late, dead = {}, {}
try:
    wait('socket', lambda: os.path.exists(sock))
    link = Link('link-000'); began = {}
    for i in range(N):
        link.say(i+1, f'gate {i:03d}?')
        wait('the held question', lambda: w.model.requests_where(L.when_user_says(f'gate {i:03d}?'))); time.sleep(.15)
        # From 20 ms before the sense comes back to 60 ms after.
        off = (i % 41 - 10) * .002
        threading.Timer(.1 + off, goes[i].set).start(); time.sleep(.1)
        link.dead = True; link.s.shutdown(socket.SHUT_RDWR); new = Link(f'link-{i+1:03d}'); link.replaced = True; began[i] = new.name
        end = time.time()+3
        while time.time() < end and not any(f'Gate {i:03d}' in t for *_, t in sent): time.sleep(.01)
        if not any(f'Gate {i:03d}' in t for *_, t in sent): late[i] = round(off*1000, 1)
        link = new
    print('not on any live connection within 3 s of the reconnect (try: answer released ms before/after it):', late, flush=True)
    time.sleep(90)
    got = {i: [(a, n) for a, n, t in sent if f'Gate {i:03d}' in t] for i in range(N)}
    print('handed to the connection that was gone:', dead)
    print('went out on the new connection, once:', sum(len(g) == 1 and g[0][1] == began[i] for i, g in got.items()))
    print('went out more than once:', {i: g for i, g in got.items() if len(g) > 1})
    print('sent only to the connection that was gone:', sorted(i for i in range(N) if i in dead and not got[i]))
    print('sent to the gone connection and again later:', {i: got[i] for i in dead if got.get(i)})
    print('never sent anywhere:', sorted(i for i in range(N) if i not in dead and not got[i]))
finally:
    w.__exit__(None, None, None)
