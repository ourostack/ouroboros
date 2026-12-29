"""One made-up agent, two made-up machines: 'old' is lost, 'new' starts from its database.
Usage: check.py <ouro-v2> <offline|remote>. Prints what a released build does."""
import json, os, pathlib, signal, sqlite3, subprocess as sp, sys, threading, time, urllib.request
BIN, MODE = os.path.abspath(sys.argv[1]), sys.argv[2]
W = pathlib.Path(os.environ.get('RUNNER_TEMP', '/tmp')) / f'w-{MODE}-{int(time.time())}'
W.mkdir()
bad = []

def check(name, ok, saw=''):
    print(('PASS ' if ok else 'FAIL ') + name + ('' if ok else f'\n     saw: {str(saw)[:900]}'), flush=True)
    if not ok: bad.append(name)

class Machine:
    def __init__(s, name):
        s.name, s.home, s.root, s.d = name, W / name, W / name / 'twin.ouro', None
        s.env = dict(os.environ, HOME=str(s.home))
        lane = {"provider": "synthetic", "model": "synthetic-1"}
        s.write('.ouro-cli/machine.json', json.dumps({"machineId": f"machine_{name}", "hostnameAliases": [f"{name}.local"]}))
        s.write('twin.ouro/agent.json', json.dumps({"name": "twin", "outward": lane, "inner": lane, "desk": False, "sync": {"enabled": MODE == 'remote'}}))
        s.write('twin.ouro/.gitignore', 'state/\n'); s.write('twin.ouro/psyche/SOUL.md', 'Helpful.')
        s.write('twin.ouro/state/copies.key', 'A' * 43 + '=\n')
        sp.run(['git', 'init', '-q', '-b', 'main', str(s.root)], check=True)
        if MODE == 'remote': sp.run(['git', '-C', str(s.root), 'remote', 'add', 'origin', str(W / 'remote.git')], check=True)
    def write(s, p, t):
        p = s.home / p; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(t)
    def desc(s):
        for p in s.root.glob('state/*.json'):
            try:
                d = json.loads(p.read_text())
                if d.get('pid') == s.d.pid and 'token' in d and 'addr' in d: return d
            except Exception: pass
    def call(s, path, body=None, t=200):
        d = s.desc()
        r = urllib.request.Request('http://' + d['addr'] + path, json.dumps(body).encode() if body else None, {'Authorization': 'Bearer ' + d['token'], 'Content-Type': 'application/json'})
        return json.loads(urllib.request.urlopen(r, timeout=t).read())
    def start(s):
        s.d = sp.Popen([BIN, 'up', '--foreground', '--synthetic', '--bundle', str(s.root)], env=s.env, stdin=sp.DEVNULL, stdout=open(s.home / 'out.log', 'a'), stderr=sp.STDOUT)
        for _ in range(300):
            try: s.call('/v1/status'); return
            except Exception: time.sleep(.3)
        raise SystemExit('no engine: ' + (s.home / 'out.log').read_text()[-2000:])
    def die(s): s.d.send_signal(signal.SIGKILL); s.d.wait()
    def tool(s, name, i, chat='desk', trust='family'):
        """The tool's whole answer, from the saved conversation."""
        s.call(f'/v1/conversations/{chat}/messages', {"message": f"/tool {name} {json.dumps(i)}", "trust": trust})
        out = [None]
        def walk(x):
            if isinstance(x, dict):
                if 'is_error' in x:
                    t = x.get('content'); out[0] = t if isinstance(t, str) else ''.join(c.get('text', '') for c in t)
                for v in x.values(): walk(v)
            elif isinstance(x, list):
                for v in x: walk(v)
        walk(json.loads((s.root / f'state/sessions/{chat}.history.json').read_text()))
        try: return json.loads(out[0])
        except Exception: return out[0]
    def tasks(s, **k):
        r = s.tool('list_scheduled_tasks', k); return {t['id']: t for t in r['scheduled_tasks']}
    def status(s, i): return s.tasks(include_completed=True).get(i, {}).get('status')
    def doctor(s, *a): return sp.run([BIN, 'doctor', '--bundle', str(s.root), *a], env=s.env, capture_output=True, text=True, timeout=200).stdout
    def turn(s, like):
        c = sqlite3.connect(f'file:{s.root}/state/ouro.db?mode=ro', uri=True)
        return c.execute("select inbound_key,status,attempts from turn_attempts where status in ('running','pending','abandoned') and inbound_key like ?", (like,)).fetchall()

def alive(n): return sp.run(['pgrep', '-f', f'^sleep {n}$'], capture_output=True).returncode == 0
def work_line(d): return [l.strip() for l in d.splitlines() if l.strip().startswith('work ')]

print(sp.run([BIN, '--version'], capture_output=True, text=True).stdout.strip(), MODE, flush=True)
if MODE == 'remote': sp.run(['git', 'init', '-q', '--bare', '-b', 'main', str(W / 'remote.git')], check=True)
old, new = Machine('old'), Machine('new')
try:
    old.start()
    if MODE == 'remote': time.sleep(20)
    life = 5 if MODE == 'remote' else 2
    def watch(n, minutes, why): return old.tool('shell', {"command": f"sleep {n}", "wake_on": "exit", "expires_in_minutes": minutes, "title": why, "prompt": f"Look at {why}"})
    made = time.time()
    short, drop, keep = watch(90001, life, 'short'), watch(90002, 600, 'dropped'), watch(90003, 600, 'kept')
    S, X, K = (w['watch_id'] for w in (short, drop, keep))
    def cut():
        try: old.tool('shell', {"command": "sleep 100"}, chat='cutoff')
        except Exception: pass
    threading.Thread(target=cut, daemon=True).start(); time.sleep(4)
    if MODE == 'remote': time.sleep(70)
    a, b = sqlite3.connect(old.root / 'state/ouro.db'), sqlite3.connect(new.root / 'state/ouro.db'); a.backup(b); a.close(); b.close()
    print('turns in the copy', new.turn('%'))
    old.die(); died = time.time()
    new.start()
    if MODE == 'remote': time.sleep(max(0, died + 215 - time.time()))
    d = new.doctor(); print('doctor:', work_line(d)); print('\n'.join(l for l in d.splitlines() if 'machine_old' in l)[:1500])
    check('3606 doctor names the lost machine', 'machine_old' in d, work_line(d))
    check('3606 doctor names each live watch', all(i in d for i in (X, K)), work_line(d))
    check('3606 doctor names the cut-off turn', 'turn `' in d, d[-900:])
    check('3606 doctor does not say nothing is stuck', 'nothing stuck' not in d, work_line(d))
    if time.time() < made + life * 60 - 5:
        check('3829 silence alone does not end a watch', new.status(S) == 'unknown' or MODE == 'offline' and new.status(S) != 'ended', new.status(S))
    r = new.tool('cancel_scheduled_task', {"id": X}); print('cancel:', str(r)[:500])
    check('3829 cancel is accepted', isinstance(r, dict) and r.get('cancelled') is True, r)
    check('3829 cancel says the job is not confirmed stopped', 'not confirmed stopped' in str(r), r)
    check('3829 it shows as cancelled', new.status(X) == 'cancelled', new.status(X))
    check('3829 it leaves the usual list', X not in new.tasks())
    time.sleep(max(0, made + life * 60 + 10 - time.time()))
    check('3829 an expired watch shows as ended', new.status(S) == 'ended', new.status(S))
    check('3829 the expired watch leaves the usual list', S not in new.tasks())
    check('3829 one that has not expired stays listed', K in new.tasks())
    r = new.tool('declare_machine_lost', {"machine": "machine_old"}, chat='stranger', trust='friend')
    check('3606 only Family can declare a machine lost', 'unknown tool' not in str(r) and 'ended_watches' not in str(r) and K in new.tasks(), r); print('a friend is told:', str(r)[:300])
    r = new.tool('declare_machine_lost', {"machine": "machine_old"}); print('declare:', json.dumps(r)[:2500])
    ended = r.get('ended_watches', {}) if isinstance(r, dict) else {}
    check('3606 the declaration says what the watch was for', 'Look at kept' in str(ended.get(K)), r)
    check('3606 it gives the input to start it again', bool((ended.get(K) or {}).get('restart')), r)
    check('3606 a cancelled watch is not offered again', bool(ended) and X not in ended, r)
    check('3606 it reports the cut-off turn', isinstance(r, dict) and bool(r.get('ended_turns')), r)
    check('3606 the watch is over', K not in new.tasks() and new.status(K) == 'cancelled', new.status(K))
    d = new.doctor(); print('doctor:', work_line(d))
    check('3606 doctor is clear afterwards', 'machine_old' not in d and 'nothing stuck' in d, work_line(d))
    check('3606 no process of the old machine was touched', alive(90002) and alive(90003))
    if MODE == 'remote':
        time.sleep(70); old.start(); time.sleep(100)
        check('3829 the old machine stops the cancelled job when it returns', not alive(90002))
        check('3606 the old machine ends the declared watch when it returns', not alive(90003))
        check('both read cancelled there', (old.status(X), old.status(K)) == ('cancelled', 'cancelled'), (old.status(X), old.status(K)))
        print('its turns', old.turn('%'))
finally:
    for m in (old, new):
        if m.d and m.d.poll() is None: m.d.terminate()
print(f'{len(bad)} failed'); sys.exit(bool(bad))
