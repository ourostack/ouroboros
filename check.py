"""Runs a released ouro-v2 and its own sense-imessage with made-up people, the offline model and a stand-in BlueBubbles.
It asks what send_message says when Messages never reports a delivery, and what doctor says of late texts on a full Mac."""
import http.server, json, os, pathlib, socket, subprocess, sys, tempfile, threading, time, urllib.request
rel = pathlib.Path(sys.argv[1]).resolve(); exe = str(rel/'ouro-v2')
home = pathlib.Path(tempfile.mkdtemp(prefix='o4684-', dir='/tmp')); root = home/'b/standin.ouro'
SAM, JO, KIT = '+15550100100', '+15550100101', '+15550100102'
for d in ('psyche', 'friends', 'state/senses', 'staging'): (root/d).mkdir(parents=True, exist_ok=True)
(root/'psyche/SOUL.md').write_text('Helpful.')
lane = {"provider": "synthetic", "model": "synthetic-1"}
def port():
    s = socket.socket(); s.bind(('127.0.0.1', 0)); p = s.getsockname()[1]; s.close(); return p
hook, bb = port(), port()
(root/'agent.json').write_text(json.dumps({"name": "standin", "outward": lane, "inner": lane,
    "senses": {"imessage": {"enabled": True, "listen": f"127.0.0.1:{hook}"}}}))
for i, n, x in (('sam', 'Sam', SAM), ('jo', 'Jo', JO), ('kit', 'Kit', KIT)):
    (root/f'friends/{i}.json').write_text(json.dumps({"id": i, "name": n, "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "imessage-handle", "externalId": x, "linkedAt": "2026-12-01T00:00:00Z"}],
        "tenantMemberships": [], "toolPreferences": {}, "notes": {}, "totalTokens": 0,
        "createdAt": "2026-12-01T00:00:00Z", "updatedAt": "2026-12-01T00:00:00Z", "schemaVersion": 1}))
posts, other = [], []
class BB(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def answer(self):
        raw = self.rfile.read(int(self.headers.get('content-length') or 0))
        path = self.path.split('?')[0]
        try: ask = json.loads(raw)
        except ValueError: ask = {}
        status, data, extra = 200, [], {}
        if path == '/api/v1/message/text':
            posts.append((time.time(), ask.get('chatGuid', ''), ask.get('message', '')))
            data = {"guid": f"SENT-{len(posts)}", "error": 0}
        elif path == '/api/v1/message/query': extra = {'metadata': {'offset': 0, 'limit': ask.get('limit'), 'count': 0, 'total': 0}}
        elif path.startswith('/api/v1/message/SENT-'):
            at, chat, _ = posts[int(path.rsplit('-', 1)[1])-1]
            data = {"guid": path.rsplit('/', 1)[1], "error": 0, "dateDelivered": None if chat.endswith(JO) else int(at*1000)}
        elif path == '/api/v1/server/info': data = {"private_api": True}
        elif path == '/api/v1/icloud/account': data = {"apple_id": "bot@example.com", "active_alias": "bot@example.com"}
        elif path.startswith('/api/v1/webhook'): data = [{"url": f"http://127.0.0.1:{hook}/webhook"}]
        else: other.append(path)
        body = json.dumps({"status": status, "data": data, **extra}).encode()
        self.send_response(status); self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(body))); self.end_headers(); self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = answer
threading.Thread(target=http.server.ThreadingHTTPServer(('127.0.0.1', bb), BB).serve_forever, daemon=True).start()
env = {'HOME': str(home), 'TMPDIR': str(home), 'PATH': '/usr/bin:/bin'}
print('===', subprocess.run([exe, '--version'], env=env, capture_output=True, text=True).stdout.strip(), flush=True)
sock, out, sout = str(home/'s.sock'), open(home/'daemon.log', 'w'), open(home/'sense.log', 'w')
p = subprocess.Popen([exe, 'up', '--foreground', '--synthetic', '--bundle', str(root), '--sense-socket', sock], env=env, cwd=home, stdout=out, stderr=out, stdin=subprocess.DEVNULL)
q = None
def bail(what):
    print('TIMED OUT:', what, 'daemon', p.poll(), 'sense', q and q.poll(), 'other', other[:20], 'posts', posts)
    for f in ('daemon.log', 'sense.log'): print('---', f); print((home/f).read_text()[-4000:])
    raise SystemExit(1)
def wait(what, f, t=120):
    end = time.time()+t
    while time.time() < end:
        try: r = f()
        except OSError: r = None
        if r: return r
        time.sleep(.1)
    bail(what)
stop = threading.Event()
try:
    wait('socket', lambda: os.path.exists(sock))
    tok = next(iter(root.glob('state/**/*imessage*token*')), None)
    if not tok:
        tok = root/'state/senses/imessage.token'; tok.write_text('a'*64); tok.chmod(0o600)
    for n in ('pw', 'hook'): (home/n).write_text(n+'-made-up-secret'); (home/n).chmod(0o600)
    q = subprocess.Popen([str(rel/'sense-imessage'), '--sense-socket', sock, '--token-file', str(tok), '--listen', f'127.0.0.1:{hook}',
        '--server-url', f'http://127.0.0.1:{bb}', '--password-file', str(home/'pw'), '--webhook-secret-file', str(home/'hook'),
        '--staging-dir', str(root/'staging')], env=env, cwd=home, stdout=sout, stderr=sout, stdin=subprocess.DEVNULL)
    n = [0]
    def say(who, text, ago=0):
        n[0] += 1
        chat = f'iMessage;-;{who}'
        body = {"type": "new-message", "data": {"guid": f"IN-{n[0]}", "text": text, "isFromMe": False, "dateCreated": int((time.time()-ago)*1000),
            "handle": {"address": who, "service": "iMessage"}, "chats": [{"guid": chat, "style": 45, "participants": [{"address": who}]}], "attachments": []}}
        def go():
            r = urllib.request.Request(f'http://127.0.0.1:{hook}/webhook?secret=hook-made-up-secret', json.dumps(body).encode(), {'content-type': 'application/json'})
            return urllib.request.urlopen(r, timeout=10).status
        def tried():
            try: return go()
            except urllib.error.HTTPError as e: print('webhook', e.code, e.read()[:200]); time.sleep(2)
        wait('webhook', tried)
        return chat
    sam = say(SAM, 'hello')
    wait('hello answered', lambda: any(c == sam for _, c, _ in posts))
    for name, who in (('Kit, delivered at once', KIT), ('Jo, never reported delivered', JO)):
        k, text = len(posts), f'The gate opens at nine, {name.split(",")[0]}.'
        say(SAM, '/tool send_message ' + json.dumps({"sense": "imessage", "conversation_id": f"iMessage;-;{who}", "text": text}))
        wait('the tool answer', lambda: any(c == sam for _, c, _ in posts[k:]), 180); time.sleep(2)
        print(f'\n## send_message to {name}: posted {sum(t == text for _, _, t in posts)} time(s). It said:')
        print('\n'.join(t for _, c, t in posts[k:] if c == sam), flush=True)
    k = len(posts); say(SAM, 'did this come late?', ago=1800)
    wait('late text answered', lambda: any(c == sam for _, c, _ in posts[k:])); time.sleep(3)
    def doctor(what):
        t = time.time(); r = subprocess.run([exe, 'doctor', '--bundle', str(root), '--json'], env=env, capture_output=True, text=True, timeout=300)
        print(f'\n## doctor, {what}: {time.time()-t:.1f} s, exit {r.returncode}')
        try: found = [d for d in json.loads(r.stdout)['data']['diagnostics'] if d['code'] == 'imessage_arrived_late']
        except (ValueError, KeyError): print(r.stdout[-1500:], r.stderr[-1500:]); return
        print('imessage says:', [x['says'] for x in json.loads(r.stdout)['data']['senses']])
        for d in found: print(json.dumps(d, indent=1))
        if not found: print('no late-text finding')
        sys.stdout.flush()
    doctor('this Mac as it is')
    if sys.platform == 'darwin' and '--full' in sys.argv:
        def freeze():
            while not stop.is_set():
                subprocess.run(['sudo', '-n', 'pkill', '-STOP', '-x', 'ctkd'], capture_output=True); time.sleep(.02)
        th = threading.Thread(target=freeze); th.start(); time.sleep(1)
        print('ctkd now:', subprocess.run('ps ax -o pid,stat,comm | grep [c]tkd', shell=True, capture_output=True, text=True).stdout.strip())
        doctor('its key helper held still, as on a full Mac')
        print('ctkd then:', subprocess.run('ps ax -o pid,stat,comm | grep [c]tkd', shell=True, capture_output=True, text=True).stdout.strip())
        stop.set(); th.join(); subprocess.run(['sudo', '-n', 'pkill', '-CONT', '-x', 'ctkd'])
        time.sleep(2); doctor('the helper going again')
finally:
    stop.set()
    for x in (q, p):
        if x:
            x.terminate()
            try: x.wait(15)
            except Exception: x.kill()
