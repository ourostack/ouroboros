"""A made-up agent whose daemon is killed around the start of a command. Usage: check.py <ouro-v2> <slow.so>"""
import json, os, pathlib, signal, subprocess as sp, sys, tempfile, threading, time, urllib.request
BIN, SLOW = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
bad = []
def check(name, ok, saw=''):
    print(('PASS ' if ok else 'FAIL ') + name + ('' if ok else f'\n     saw: {str(saw)[:900]}'), flush=True)
    if not ok: bad.append(name)
def alive(pid):
    try: return open(f'/proc/{pid}/stat').read().rsplit(')', 1)[1].split()[0] != 'Z'
    except OSError: return False
class Agent:
    def __init__(s):
        s.home = pathlib.Path(tempfile.mkdtemp()); s.root = s.home / 'made-up.ouro'
        (s.root / 'psyche').mkdir(parents=True); (s.root / 'psyche/SOUL.md').write_text('Helpful.')
        (s.root / '.gitignore').write_text('state/\n')
        lane = {"provider": "synthetic", "model": "synthetic-1"}
        (s.root / 'agent.json').write_text(json.dumps({"name": "made-up", "outward": lane, "inner": lane, "desk": False}))
        s.mark = s.home / 'writing-the-note'
    def start(s, slow=False):
        env = dict(os.environ, HOME=str(s.home))
        if slow: env.update(LD_PRELOAD=SLOW, SLOW_MARK=str(s.mark))
        s.d = sp.Popen([BIN, 'up', '--foreground', '--synthetic', '--bundle', str(s.root)], env=env, stdin=sp.DEVNULL, stdout=open(s.home / 'out.log', 'a'), stderr=sp.STDOUT)
        for _ in range(200):
            try: s.call('/v1/status'); return
            except Exception: time.sleep(.3)
        raise SystemExit('no engine: ' + (s.home / 'out.log').read_text()[-2000:])
    def desc(s):
        for p in s.root.glob('state/*.json'):
            try:
                d = json.loads(p.read_text())
                if d.get('pid') == s.d.pid and 'token' in d and 'addr' in d: return d
            except Exception: pass
    def call(s, path, body=None):
        d = s.desc()
        r = urllib.request.Request('http://' + d['addr'] + path, json.dumps(body).encode() if body else None, {'Authorization': 'Bearer ' + d['token'], 'Content-Type': 'application/json'})
        return json.loads(urllib.request.urlopen(r, timeout=200).read())
    def ask(s, command):
        m = {"message": "/tool shell " + json.dumps({"command": command, "cwd": str(s.root)}), "inbound_key": "k", "trust": "family"}
        def go():
            try: s.call('/v1/conversations/desk/messages', m)
            except Exception: pass
        t = threading.Thread(target=go, daemon=True); t.start(); return t
    def lines(s, f):
        try: return (s.root / f).read_text().split()
        except OSError: return []
    def kill(s): s.d.send_signal(signal.SIGKILL); s.d.wait()
def until(what, look, t=60):
    end = time.time() + t
    while time.time() < end:
        if look(): return True
        time.sleep(.02)
    print('never:', what, flush=True); return False
CMD = 'echo $$ >> starts; sleep 15; echo $$ >> ends'

print('== the daemon dies before it has written the command down')
a = Agent(); a.start(slow=True); a.ask(CMD)
check('the note is being written', until('note', a.mark.exists))
time.sleep(2)
before = a.lines('starts')
a.kill()
check('the command had not begun before it was written down', not before, before)
a.start()
time.sleep(3)
check('nothing of the first daemon still runs beside the next one', not any(alive(p) for p in before), before)
time.sleep(25)
print('     begun:', a.lines('starts'), 'finished:', a.lines('ends'), flush=True)
check('it never finished twice', len(a.lines('ends')) <= 1, a.lines('ends'))
a.kill()

print('== the daemon dies while the command runs')
a = Agent(); a.start(); a.ask(CMD)
check('the command begins', until('start', lambda: a.lines('starts')))
first = a.lines('starts')[0]; time.sleep(1); a.kill()
a.start()
check('the next daemon ends it', until('end', lambda: not alive(first), 10))
check('it did not finish', first not in a.lines('ends'), a.lines('ends'))
a.kill()

print('== nothing goes wrong, even with a slow disk')
a = Agent(); a.start(slow=True); t = a.ask('echo fine > said; echo $$ >> starts'); t.join(60)
check('the command runs once', (a.lines('said'), len(a.lines('starts'))) == (['fine'], 1), (a.lines('said'), a.lines('starts')))
a.kill()
print(len(bad), 'failed'); sys.exit(bool(bad))
