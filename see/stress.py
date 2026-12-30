"""stress.py <crate dir> <runs> <at once> <busy processes> <filter> <cargo test args...>: runs the built tests over and over, counts what fails."""
import collections, concurrent.futures as cf, json, os, re, subprocess, sys, time
d, runs, once, hogs, only, *args = sys.argv[1:]; runs, once, hogs = int(runs), int(once), int(hogs)
out = subprocess.run(["cargo", "test", "--locked", "--no-run", "--message-format=json", *args], cwd="repo/engine", stdout=subprocess.PIPE, text=True, check=True).stdout
exe = [m["executable"] for m in map(json.loads, filter(lambda l: l.startswith("{"), out.splitlines())) if m.get("executable") and m.get("profile", {}).get("test")]
assert len(exe) == 1, exe
busy = [subprocess.Popen([sys.executable, "-c", "while 1: pass"]) for _ in range(hogs)]
def one(n):
    t = time.time(); r = subprocess.run([exe[0], *only.split(",")], cwd=f"repo/engine/{d}", capture_output=True, text=True, errors="replace")
    o = r.stdout + r.stderr; return r.returncode, time.time() - t, re.findall(r"^test (\S+) \.\.\. FAILED", o, re.M), re.findall(r"test result: .*", o)[-1:], re.findall(r".*(?:already in use|AddrInUse|10048|assertion.*elapsed|assertion.*duration).*", o)[:3], o
bad = 0; names = collections.Counter(); where = collections.Counter(); slow = []; last = ""
with cf.ThreadPoolExecutor(once) as ex:
    for code, took, failed, tail, said, o in ex.map(one, range(runs)):
        slow.append(took); last = tail; bad += code != 0; names.update(failed); where.update(a.replace("\\","/")[-70:] + " " + b.strip()[:110] for a, b in re.findall(r"panicked at (\S+:\d+):\d+:\n(.*)", re.sub(r"127\.0\.0\.1:\d{2,5}", "127.0.0.1:PORT", o)));
        if code and bad <= 2: print(o[-3000:])
for b in busy: b.kill()
head = subprocess.run(["git", "log", "-1", "--format=%h %cI %s"], cwd="repo", capture_output=True, text=True).stdout.strip()
print("RESULT", json.dumps({"commit": head, "os": sys.platform, "runs": runs, "runs with a failure": bad, "where": where.most_common(14), "failed": names.most_common(14), "slowest run s": round(max(slow)), "a run": last}))
