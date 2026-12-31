"""A released ouro-v2 with a scripted model: does a short habit start while a long one still runs?"""
import pathlib, subprocess, sys, threading, time
sys.path.insert(0, str(pathlib.Path(__file__).parent/'engine/tools/lived-in'))
import run_lived_in as L
rel = pathlib.Path(sys.argv[1]).resolve()
print('===', subprocess.run([rel/'ouro-v2', '--version'], capture_output=True, text=True).stdout.strip())
HOLD = 110
def note(title, cadence): return L.habit_note(title, cadence, 'active')
ctx = L.Context(rel)
with L.World('P', ctx, habits={'long-one.md': note('Long one', '1h'), 'short-one.md': note('Short one', '20s')}) as w:
    release = threading.Event()
    long, short = L.when_habit_is_asked('long-one'), L.when_habit_is_asked('short-one')
    w.model.add_rule('long', long, L.Reply(text='The long one ran.', hold=release, hold_s=HOLD))
    w.model.add_rule('short', short, L.Reply(text='The short one ran.'))
    w.start_daemon()
    if not L.wait_until(lambda: w.model.requests_where(long), 90, .2): raise SystemExit('the long habit never started: ' + w.log_tail('ouro-v2'))
    began = w.model.requests_where(long)[0].arrived
    time.sleep(100)
    held = not w.model.requests_where(long)[0].answered
    during = [round(r.arrived-began, 1) for r in w.model.requests_where(short)]
    ended = [x.get('outcome') for x in w.habit_receipts('short-one')]
    release.set(); time.sleep(45)
    print('the long habit was still running after 100 s:', held)
    print('the short habit (every 20 s) started at, in seconds from the long one starting:', during, 'receipts', ended)
    print('all short starts after the long one ended too:', [round(r.arrived-began, 1) for r in w.model.requests_where(short)])
    print('long habit runs:', len(w.model.requests_where(long)), [x.get('outcome') for x in w.habit_receipts('long-one')])
    print('SHORT STARTED DURING LONG:', held and sum(t > 1 for t in during))
