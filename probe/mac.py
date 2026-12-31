"""A made-up agent whose daemon is killed around the start of a command. On a Mac. Usage: mac.py <ouro-v2>
A pipe stands where each command's note would go, so writing the note waits for a reader, as on a stalled disk."""
import json, os, pathlib, signal, subprocess as sp, sys, tempfile, threading, time, urllib.request
BIN = os.path.abspath(sys.argv[1])
NOTES = 'state/foreground'
bad = []
def check(name, ok, saw=''):
    print(('PASS ' if ok else 'FAIL ') + name + ('' if ok else f'\n     saw: {str(saw)[:900]}'), flush=True)
    if not ok: bad.append(name)
def alive(pid):
    stat = sp.run(['ps', '-o', 'stat=', '-p', str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(stat) and not stat.startswith('Z')
class Agent:
    def __init__(s):
        s.home = pathlib.Path(tempfile.mkdtemp()); s.root = s.home / 'made-up.ouro'
        (s.root / 'psyche').mkdir(parents=True); (s.root / 'psyche/SOUL.md').write_text('Helpful.')
        (s.root / '.gitignore').write_text('state/\n')
        lane = {"provider": "synthetic", "model": "synthetic-1"}
        (s.root / 'agent.json').write_text(json.dumps({"name": "made-up", "outward": lane, "inner": lane, "desk": False}))
    def start(s):
        env = dict(os.environ, HOME=str(s.home))
        s.d = sp.Popen([BIN, 'up', '--foreground', '--synthetic', '--bundle', str(s.root)], env=env, stdin=sp.DEVNULL, stdout=open(s.home / 'out.log', 'a'), stderr=sp.STDOUT)
        for _ in range(200):
            try: s.call('/v1/status'); return
            except Exception: time.sleep(.3)
        raise SystemExit('no engine: ' + (s.home / 'out.log').read_text()[-2000:])
    def hold(s):
        s.notes = s.root / NOTES; s.notes.mkdir(parents=True, exist_ok=True)
        for pid in range(1, 100000): os.mkfifo(s.notes / f'{pid}.json')
    def unhold(s):
        for p in s.notes.glob('*.json'):
            if p.is_fifo(): p.unlink()
    def children(s):
        return sp.run(['pgrep', '-P', str(s.d.pid)], capture_output=True, text=True).stdout.split()
    def read_note(s, t=60):
        end = time.time() + t
        fds = {}
        while time.time() < end:
            for pid in s.children():
                if pid not in fds: fds[pid] = os.open(s.notes / f'{pid}.json', os.O_RDONLY | os.O_NONBLOCK)
                try: got = os.read(fds[pid], 65536)
                except BlockingIOError: got = b''
                if got: return pid, json.loads(got)
            time.sleep(.02)
        return None, None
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
a = Agent(); a.start(); a.hold(); a.ask(CMD)
check('a process is there for the command', until('child', a.children))
time.sleep(5)
waiting = a.children()
print('     processes:', waiting, flush=True)
before = a.lines('starts')
a.kill()
a.unhold()
check('the command had not begun before it was written down', not before, before)
a.start()
time.sleep(3)
check('nothing of the first daemon still runs beside the next one', not any(alive(p) for p in set(before + waiting)), (before, waiting))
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
a = Agent(); a.start(); a.hold(); t = a.ask('echo fine > said; echo $$ >> starts'); time.sleep(5)
print('     begun before its note was read:', a.lines('starts'), flush=True)
pid, note = a.read_note(); t.join(60)
check('the held note names the command', note and str(note['pid']) == pid, (pid, note))
check('the command runs once', (a.lines('said'), len(a.lines('starts'))) == (['fine'], 1), (a.lines('said'), a.lines('starts')))
a.kill()
print(len(bad), 'failed'); sys.exit(bool(bad))
