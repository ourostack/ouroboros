"""A released ouro-v2 whose sense reconnects in the middle of a turn: which connection gets the answer, and how often?"""
import json, os, pathlib, socket, subprocess, sys, tempfile, threading, time
sys.path.insert(0, str(pathlib.Path(__file__).parent/'engine/tools/lived-in'))
import run_lived_in as L
rel = pathlib.Path(sys.argv[1]).resolve()
print('===', subprocess.run([rel/'ouro-v2', '--version'], capture_output=True, text=True).stdout.strip(), flush=True)
SAM = L.FRIEND_HANDLE
w = L.World('L', L.Context(rel)).__enter__()
go = threading.Event(); ask = L.when_user_says('When does the gate open?')
w.model.add_rule('gate', ask, L.Reply(text='The gate-opens at nine.', hold=go, hold_s=100))
w.model.add_rule('hello', L.when_user_says('hello'), L.Reply(text='hello to you.'))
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
        self.name, self.acks, self.closed = name, {}, None
        self.s = socket.socket(socket.AF_UNIX); self.s.connect(sock); self.f = self.s.makefile('r')
        self.put({"id": 0, "method": "sense.handshake", "params": {"sense_id": "imessage", "protocol_version": "1.0", "capabilities": {}, "max_inflight": 8, "token": tok.read_text().strip()}})
        said = json.loads(self.f.readline()); print(name, 'handshake', said.get('error') or 'ok', flush=True)
        threading.Thread(target=self.read, daemon=True).start()
        self.put({"method": "sense.health", "params": {"status": "running"}})
    def put(self, o): self.s.sendall((json.dumps({"jsonrpc": "2.0", **o})+'\n').encode())
    def read(self):
        try:
            for l in self.f:
                m = json.loads(l)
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
        a = wait('ack', lambda: self.acks.get(i)); print(self.name, 'took message', i, a.get('error') or 'ok', flush=True)
try:
    wait('socket', lambda: os.path.exists(sock))
    one = Link('first')
    one.say(1, 'hello'); wait('hello answered', lambda: any('hello' in t for *_, t in sent)); time.sleep(3)
    one.say(2, 'When does the gate open?')
    wait('the held question', lambda: w.model.requests_where(ask)); time.sleep(2)
    two = Link('second'); at = round(time.time()-start, 1); time.sleep(5); go.set()
    answer = lambda: [x for x in sent if 'gate-opens' in x[2]]
    end = time.time()+60
    while time.time() < end and not answer(): time.sleep(.2)
    print('reconnected at', at, 's; first connection closed at', one.closed)
    print('60 s after the reconnect or once answered:', answer())
    time.sleep(90)
    print('90 s later:', answer())
    print('everything sent:'); [print(' ', x) for x in sent]
    got = answer(); print('ANSWERED ONCE ON THE NEW CONNECTION:', len(got) == 1 and got[0][1] == 'second', 'after', got and round(got[0][0]-at, 1), 's')
    if not got: print(w.log_tail('ouro-v2', 40))
finally:
    w.__exit__(None, None, None)
