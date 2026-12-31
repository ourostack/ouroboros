"""Runs a released ouro-v2 and its own sense-imessage with made-up people, the offline model and a stand-in BlueBubbles.
BlueBubbles answers some texts after 17 s, longer than the sense waits. It asks what doctor says then, and once Messages shows what became of them."""
import urllib.parse, http.server, json, os, pathlib, socket, subprocess, sys, tempfile, threading, time, urllib.request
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
posts, other, rows, fate = [], [], {}, {}
class BB(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def answer(self):
        raw = self.rfile.read(int(self.headers.get('content-length') or 0))
        path = self.path.split('?')[0]
        try: ask = json.loads(raw)
        except ValueError: ask = {}
        status, data, extra = 200, [], {}
        if path == '/api/v1/message/text':
            chat, text = ask.get('chatGuid', ''), ask.get('message', '')
            slow = text in fate
            if slow: time.sleep(17)
            posts.append((time.time(), chat, text))
            now = int(time.time()*1000)
            if slow:
                rows.setdefault(chat, []).append({"guid": f"SENT-{len(posts)}", "isFromMe": True, "text": text, "attachments": [], "dateCreated": now-3000,
                    "error": 0 if fate[text] else 22, "isSent": fate[text], "dateDelivered": now if fate[text] else None})
            data = {"guid": f"SENT-{len(posts)}", "error": 0}
        elif path == '/api/v1/message/query': extra = {'metadata': {'offset': 0, 'limit': ask.get('limit'), 'count': 0, 'total': 0}}
        elif path.startswith('/api/v1/chat/') and path.endswith('/message'): data = rows.get(urllib.parse.unquote(path.split('/')[4]), [])
        elif path.startswith('/api/v1/message/SENT-'):
            at, chat, _ = posts[int(path.rsplit('-', 1)[1])-1]
            data = {"guid": path.rsplit('/', 1)[1], "error": 0, "dateDelivered": None}
        elif path == '/api/v1/server/info': data = {"private_api": True}
        elif path == '/api/v1/icloud/account': data = {"apple_id": "bot@example.com", "active_alias": "bot@example.com"}
        elif path.startswith('/api/v1/webhook'): data = [{"url": f"http://127.0.0.1:{hook}/webhook"}]
        else: other.append(path)
        body = json.dumps({"status": status, "data": data, **extra}).encode()
        self.send_response(status); self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(body))); self.end_headers()
        try: self.wfile.write(body)
        except OSError: pass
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
    def doctor(what):
        r = subprocess.run([exe, 'doctor', '--bundle', str(root), '--json'], env=env, capture_output=True, text=True, timeout=300)
        print(f'\n## doctor, {what}: exit {r.returncode}')
        try: d = json.loads(r.stdout)['data']
        except (ValueError, KeyError): print(r.stdout[-1500:], r.stderr[-1500:]); return
        probe = d.get('self_healing', {}).get('imessage_probe') or {}
        print('probe:', json.dumps(probe)[:900])
        print('counts:', {k: probe.get(k) for k in ('ok', 'consecutive_send_failures', 'unanswered_sends', 'last_error')})
        print('imessage line:', [(x.get('ok'), x['says']) for x in d['senses'] if x['sense'] == 'imessage'])
        for x in d['diagnostics']:
            if 'imessage' in json.dumps(x).lower(): print(' ', x['severity'], x['code'], '|', x['message'][:300], '|', x.get('repair', '')[:300])
        sys.stdout.flush()
    def send(who, text, arrives):
        fate[text] = arrives; k = len(posts)
        say(SAM, '/tool send_message ' + json.dumps({"sense": "imessage", "conversation_id": f"iMessage;-;{who}", "text": text}))
        wait('the tool answer', lambda: any(c == sam for _, c, _ in posts[k:]), 180)
        print(f'\n# slow text {text!r}: posted {sum(t == text for *_, t in posts)} time(s). The agent was told:')
        print('\n'.join(t for _, c, t in posts[k:] if c == sam)[:900], flush=True)
    doctor('before any slow text')
    send(JO, 'The gate opens at nine.', True); send(JO, 'Bring the blue key.', True)
    doctor('right after two slow texts')
    time.sleep(100); doctor('100 s later, Messages shows both delivered')
    send(KIT, 'The gate shuts at ten.', False)
    time.sleep(100); doctor('100 s after a slow text that Messages shows as failed')
    print('posts', [(c[-4:], t[:40]) for _, c, t in posts], 'other', sorted(set(other)))
finally:
    stop.set()
    for x in (q, p):
        if x:
            x.terminate()
            try: x.wait(15)
            except Exception: x.kill()
