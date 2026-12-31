"""A made-up agent whose open ask has parts that wait. Reads the ask from its store, as another program would.
Usage: check.py <ouro-v2> <with|without>. Each start of the daemon sweeps once."""
import json, os, pathlib, signal, sqlite3, subprocess as sp, sys, tempfile, time
BIN, FIXED = os.path.abspath(sys.argv[1]), sys.argv[2] == 'with'
bad = []
def check(name, ok, saw=''):
    print(('PASS ' if ok else 'FAIL ') + name + ('' if ok else f'\n     saw: {str(saw)[:900]}'), flush=True)
    if not ok: bad.append(name)
home = pathlib.Path(tempfile.mkdtemp()); root = home / 'made-up.ouro'; db = root / 'state/ouro.db'
(root / 'psyche').mkdir(parents=True); (root / 'psyche/SOUL.md').write_text('Helpful.')
(root / '.gitignore').write_text('state/\n')
lane = {"provider": "synthetic", "model": "synthetic-1"}
(root / 'agent.json').write_text(json.dumps({"name": "made-up", "outward": lane, "inner": lane}))
NAMES = ['old', 'open', 'merged', 'both', 'words', 'none', 'finished']
def card(**evidence):
    rows = ''.join(f"| {n} | - | - | {'delivered' if n == 'finished' else 'in progress'} | {evidence.get(n, '-')} |\n" for n in NAMES)
    p = root / 'desk/trips/boat/task.md'; p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(f"---\nstatus: processing\n---\n## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n{rows}")
def sweep():
    """One run of the daemon, long enough for its sweep. Returns when it ran."""
    look = root / 'state/waits-looked.json'
    was = look.read_text() if look.exists() else None
    began = int(time.time() * 1000)
    d = sp.Popen([BIN, 'up', '--foreground', '--synthetic', '--bundle', str(root)], env=dict(os.environ, HOME=str(home)), stdin=sp.DEVNULL, stdout=open(home / 'out.log', 'a'), stderr=sp.STDOUT)
    end = time.time() + (120 if FIXED else 60)
    while time.time() < end and d.poll() is None and not (look.exists() and look.read_text() != was): time.sleep(.3)
    seen = look.exists() and look.read_text() != was
    alive = d.poll() is None
    time.sleep(1); d.send_signal(signal.SIGTERM)
    try: d.wait(30)
    except sp.TimeoutExpired: d.kill(); d.wait()
    if not alive or (FIXED and not seen): raise SystemExit(f'no sweep, alive={alive}: ' + (home / 'out.log').read_text()[-2500:])
    return began, int(time.time() * 1000)
def body():
    with sqlite3.connect(db) as c: return json.loads(c.execute("select body from obligations where id='boat'").fetchone()[0])
def waits(): return {s['step']: s.get('wait') for s in body()['steps']}
def show(what, w): print(f'== {what}'); [print('    ', k, json.dumps(v)) for k, v in w.items()]; sys.stdout.flush()

sweep()
at = time.strftime('%Y-%m-%dT%H:%M:%S.000Z', time.gmtime(time.time() - 86400))
ask = {"status": "asked", "origin": {"friendId": "friend-owner"}, "words": "fix the boat", "keptBy": "trips/boat", "steps": [{"step": n} for n in NAMES], "createdAt": at, "updatedAt": at}
with sqlite3.connect(db) as c: c.execute("insert into obligations(id,lane,body,generation) values('boat','outward',?,1)", (json.dumps(ask),))
OPEN, MERGED = 'ourostack/housesitter#1973', 'ourostack/ouroboros#5329'
card(old=f'waits for {OPEN}'); sweep(); w = waits(); show('a wait that was already going on', w)
if not FIXED:
    card(old=f'waits for {OPEN}', open=f'waits for {OPEN}', merged=f'waits for {MERGED} to merge'); sweep(); w = waits(); show('the release before it', w)
    check('it saves no wait at all', not any(w.values()), w)
    print(len(bad), 'failed'); sys.exit(bool(bad))
check('its start is not known, so since is null', w['old'] == {"state": "waiting", "reason": f"{OPEN} to close", "since": None}, w['old'])

now = dict(old=f'waits for {OPEN}', open=f'waits for {OPEN}', merged=f'waits for {MERGED} to merge', both=f'waits for {MERGED} and {OPEN} to close', words="waits for Sam's answer", none='in hand', finished=f'waits for {OPEN}')
card(**now); a, b = sweep(); w = first = waits(); show('new waits', w)
check('an open issue is waiting, since this sweep', w['open'] and w['open']['state'] == 'waiting' and w['open']['since'] and a <= w['open']['since'] <= b, (a, b, w['open']))
api = json.loads(sp.run(['gh', 'api', 'repos/ourostack/ouroboros/pulls/5329'], capture_output=True, text=True).stdout)['merged_at']
import calendar
merged = calendar.timegm(time.strptime(api, '%Y-%m-%dT%H:%M:%SZ')) * 1000
check('a merged pull request is ready, since it merged', w['merged'] == {"state": "ready", "reason": f"{MERGED} merged", "since": merged}, (merged, w['merged']))
check('with one of two done, it still waits for the other', w['both'] and w['both']['state'] == 'waiting' and w['both']['reason'] == f'{OPEN} to close', w['both'])
check("a wait in words is unknown, in the card's words", w['words'] and w['words']['state'] == 'unknown' and w['words']['reason'] == "waits for Sam's answer", w['words'])
check('a part that says no wait has none', w['none'] is None, w['none'])
check('a delivered part has none', w['finished'] is None, w['finished'])
check('the ask still says when it last changed', body()['updatedAt'] == at)

sweep(); w = waits(); show('nothing changed', w); check('every since stays', w == first, w)
card(**{**now, 'open': 'in hand'}); sweep(); w = waits(); check('a wait that ended is gone', w['open'] is None, w['open'])
card(**now); a, b = sweep(); w = waits(); show('the same wait again', w)
check('it gets a new since', w['open'] and w['open']['since'] and w['open']['since'] > first['open']['since'] and a <= w['open']['since'] <= b, (first['open'], w['open']))
check('the others keep theirs', {k: v for k, v in w.items() if k != 'open'} == {k: v for k, v in first.items() if k != 'open'}, w)
print(len(bad), 'failed'); sys.exit(bool(bad))
