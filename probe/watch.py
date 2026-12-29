"""Run a test program; when it stops finishing tests, show what it waits for."""
import os, re, subprocess, sys, time
log, quiet, most = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
env = dict(os.environ, DYLD_INSERT_LIBRARIES=os.environ["WIDEN_LIB"])
out = open(log, "wb")
run = subprocess.Popen(sys.argv[4:], stdout=out, stderr=subprocess.STDOUT, env=env)
def sh(line):
    return subprocess.run(["/bin/sh", "-c", line], stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout.decode(errors="replace")
began = last = time.time(); done = 0
while run.poll() is None and time.time() - began < most and time.time() - last < quiet:
    time.sleep(5)
    now = len(re.findall(r"\.\.\. (?:ok|FAILED)", open(log, errors="replace").read()))
    if now != done: done, last = now, time.time()
text = open(log, errors="replace").read()
print(f"FINISHED {done} tests, code {run.poll()}, {time.time()-began:.0f} s, no test for {time.time()-last:.0f} s")
if run.poll() is None:
    slow = re.findall(r"^test (\S+) has been running", text, re.M)
    ended = set(re.findall(r"^test (\S+).*?\.\.\. (?:ok|FAILED)", text, re.M))
    for name in slow:
        if name not in ended: print("STUCK", name)
    print("== children"); print(sh(f"ps -axo pid,ppid,etime,stat,command | cut -c1-200 | grep -E 'PID|ouro_daemon|sysctl|/ps |sleep' | grep -v grep"))
    sh(f"sample {run.pid} 1 -mayDie -file /tmp/s.txt")
    sample = open("/tmp/s.txt", errors="replace").read()
    graph = sample.split("Call graph:")[-1].split("Total number")[0]
    for thread in re.split(r"\n(?=    \d+ Thread_)", graph):
        keep = [l[:220] for l in thread.split("\n") if re.search(r"Thread_|booted_at|inspect|scan|output|read_to_end|exec::run|\bread\b|poll|scanning|Mutex|wait4|canary", l)]
        if any(re.search(r"booted_at|inspect|output|exec::run|canary|scanning", l) for l in keep): print("\n".join(keep[:40]))
    print("== pipes (peer addresses pair up)"); print(sh("lsof -nP -c ouro_daemon -c sleep -c bash | grep -E 'COMMAND|PIPE' | head -400"))
    helpers = sh(f"pgrep -P {run.pid}").split()
    before = done
    for pid in helpers: sh(f"kill -9 {pid}")
    print("ENDED its children:", len(helpers))
    for _ in range(12):
        time.sleep(5)
        if run.poll() is not None: break
    after = open(log, errors="replace").read()
    print(f"FREED {len(re.findall(r'[.]{3} (?:ok|FAILED)', after)) - before} more tests finished within 60 s, code {run.poll()}")
    run.kill()
