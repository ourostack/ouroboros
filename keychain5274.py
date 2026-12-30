"""#5274: three rarer ways a keychain dialog can come back, with keychains made for this run."""
import os, pathlib, re, signal, subprocess, sys, time
if os.environ.get("GITHUB_ACTIONS") != "true": sys.exit("Only on a GitHub Mac: this changes the default keychain.")
T = pathlib.Path(os.environ["RUNNER_TEMP"]); SHOTS = T / "shots"; SHOTS.mkdir(exist_ok=True)
FIX = pathlib.Path("src").resolve(); PW = "made-up"
MAIN, OTHER = T / "main5274.keychain-db", T / "other5274.keychain-db"
SVC, ACC = "ouro.vault", "https://vault.example.test:madeup@example.test"
def say(*a): print(*a, flush=True)
def sec(*a): return subprocess.run(["security", *map(str, a)], capture_output=True, text=True, timeout=40)
def swift(name, code):
    (T / f"{name}.swift").write_text(code); r = subprocess.run(["swiftc", "-suppress-warnings", "-o", str(T / name), str(T / f"{name}.swift")], capture_output=True, text=True)
    if r.returncode: sys.exit(r.stderr)
swift("win", """import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as! [[String: Any]]
for w in all { let o = w["kCGWindowOwnerName"] as? String ?? ""; if (o.contains("Security") || o.contains("coreauth") || o.contains("authd")) && (w["kCGWindowIsOnscreen"] as? Int ?? 0) == 1 { print(o, w["kCGWindowOwnerPID"] ?? "", w["kCGWindowBounds"] ?? "") } }""")
KEYS = """import CoreGraphics
import Foundation
func key(_ k: CGKeyCode) { for d in [true, false] { CGEvent(keyboardEventSource: nil, virtualKey: k, keyDown: d)!.post(tap: .cghidEventTap); usleep(30000) } }
"""
swift("type", KEYS + """for u in CommandLine.arguments[1].utf16 { var c = u; for d in [true, false] { let e = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: d)!; e.keyboardSetUnicodeString(stringLength: 1, unicodeString: &c); e.post(tap: .cghidEventTap); usleep(30000) } }
key(36)""")
swift("escape", KEYS + "key(53)")
def dialogs(when):
    out = subprocess.run([str(T / "win")], capture_output=True, text=True).stdout.strip().splitlines()
    say(f"   DIALOGS {when}: {len(out)} |", "; ".join(re.sub(r"\s+", " ", x) for x in out)[:400]); return len(out)
def snap(name): subprocess.run(["screencapture", "-x", str(SHOTS / f"{name}.png")])
def clear(): subprocess.run(["sudo", "-n", "killall", "-KILL", "SecurityAgent"], capture_output=True); time.sleep(3)
def fresh(other=False):
    clear()
    for k in (MAIN, OTHER): sec("delete-keychain", k)
    for k in (MAIN, OTHER) if other else (MAIN,): sec("create-keychain", "-p", PW, k); sec("set-keychain-settings", k); sec("unlock-keychain", "-p", PW, k)
    sec("default-keychain", "-s", MAIN); sec("list-keychains", "-s", *((MAIN, OTHER) if other else (MAIN,)))
    for p in pathlib.Path.home().rglob(".ouro-cli/vault-unlock-sealed/*"): p.unlink()
def later(name, *steps):
    """Runs (seconds, action, argument) steps beside a waiting command."""
    script = "; ".join(f"sleep {s}; screencapture -x '{SHOTS}/{name}-{i}.png'; echo '   PRESS {a} at step {i}'; '{T}/{a}' {b}" for i, (s, a, b) in enumerate(steps, 1))
    return subprocess.Popen(["bash", "-c", script]) if steps else None
def raw(name, cmd, given=None, steps=(), wait=30):
    side = later(name, *steps); t = time.time()
    p = subprocess.Popen(["security", *map(str, cmd)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try: o, e = p.communicate(given, timeout=wait); code = p.returncode
    except subprocess.TimeoutExpired: p.kill(); o, e = p.communicate(); code = "NO ANSWER"
    say(f"FACT {name}: exit {code} after {time.time() - t:.1f} s | out {o.strip()[:120]!r} | err {e.strip()[:300]!r}")
    if side: side.wait()
    time.sleep(2); dialogs("after it"); snap(f"{name}-after")
    return code
(T / "ouro.js").write_text("""const v=require(process.argv[2]+'/dist/repertoire/vault-unlock.js'),{execFileSync}=require('child_process')
const c={agentName:'madeup',email:'madeup@example.test',serverUrl:'https://vault.example.test'}
for(let i=1;i<=Number(process.argv[5]||3);i++){const t=Date.now();let said
try{if(process.argv[4]==='save'){v.storeVaultUnlockSecret(c,'Made-up-1');said='saved'}else{v.readVaultUnlockSecret(c);said='read ok'}}catch(e){said='ERROR '+e.message.replace(/\\s+/g,' ').slice(0,700)}
const took=Date.now()-t;execFileSync('sleep',['2']);const n=execFileSync(process.argv[3]).toString().split('\\n').filter(Boolean).length
console.log(`FACT   ${process.argv[4]} ${i}: ${(took/1000).toFixed(1)} s, dialogs on screen ${n} | ${said}`)}""")
def ouro(name, what="read", steps=(), times=3):
    say(f"-- Ouro, one process, {what} x{times}: {name}"); side = later(name, *steps)
    r = subprocess.run(["node", str(T / "ouro.js"), str(FIX), str(T / "win"), what, str(times)], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=200)
    say("\n".join(l for l in r.stdout.splitlines() if l.startswith("FACT")), r.stderr[-400:]);
    if side: side.wait()
    snap(f"{name}-after")
FIND = ["find-generic-password", "-s", SVC, "-a", ACC, "-w"]
def item(where, trust): say("   made the item:", sec("add-generic-password", "-s", SVC, "-a", ACC, "-w", "x", *(["-T", "/usr/bin/true"] if trust == "another app" else []), where).returncode)
sealed = "const v=require(process.argv[1]+'/dist/repertoire/vault-unlock.js');v.storeVaultUnlockSecret({agentName:'madeup',email:'madeup@example.test',serverUrl:'https://vault.example.test'},'Made-up-1',{store:'sealed-file'});console.log('sealed')"
say("macOS", subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip())

swift("always", KEYS + """for u in CommandLine.arguments[1].utf16 { var c = u; for d in [true, false] { let e = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: d)!; e.keyboardSetUnicodeString(stringLength: 1, unicodeString: &c); e.post(tap: .cghidEventTap); usleep(30000) } }
usleep(500000)
for t in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] { CGEvent(mouseEventSource: nil, mouseType: t, mouseCursorPosition: CGPoint(x: 442, y: 308), mouseButton: .left)!.post(tap: .cghidEventTap); usleep(80000) }""")
STATUS = """ObjC.import("Security")
function run(argv) { const k = Ref(), s = Ref(); const o = $.SecKeychainOpen(argv[0], k), g = $.SecKeychainGetStatus(k[0], s); return [o, g, s[0], s[0] & 1 ? "open" : "locked"].join(" ") }"""
def quiet(name, cmd, show=600):
    """A question that should open no dialog."""
    before = dialogs(f"before {name}"); t = time.time()
    try: r = subprocess.run([*map(str, cmd)], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15); code, out = r.returncode, r.stdout + r.stderr
    except subprocess.TimeoutExpired as e: code, out = "NO ANSWER", str(e.stdout) + str(e.stderr)
    took = time.time() - t; time.sleep(2); after = dialogs(f"after {name}"); snap(name)
    say(f"FACT {name}: exit {code} in {took:.2f} s, {'NO new dialog' if after <= before else 'A NEW DIALOG'} | " + re.sub(r"\s+", " ", out)[:show]); return out
def status(name, where): return quiet(name, ["osascript", "-l", "JavaScript", "-e", STATUS, where])
META = ["security", "find-generic-password", "-s", SVC, "-a", ACC]
def acl(name, where): return quiet(name, ["security", "dump-keychain", "-a", where], 1800)

say("\n## A. asking where the item is, and whether that keychain is open, with no dialog")
fresh(True); item(OTHER, "security")
quiet("A1-meta-open", META); status("A2-status-open", OTHER)
sec("lock-keychain", OTHER)
quiet("A3-meta-locked", META); status("A4-status-locked", OTHER); quiet("A5-list", ["security", "list-keychains"])
quiet("A6-status-missing-file", ["osascript", "-l", "JavaScript", "-e", STATUS, T / "nothing.keychain-db"])

say("\n## B. the item's access list, before and after it is approved")
fresh(); item(MAIN, "another app")
one = acl("B1-acl-before", MAIN)
raw("B2-deny", FIND, steps=[(6, "escape", "")]); two = acl("B3-acl-after-deny", MAIN)
raw("B4-allow-once", FIND, steps=[(6, "type", PW)]); three = acl("B5-acl-after-allow-once", MAIN)
raw("B6-always-allow", FIND, steps=[(6, "always", PW)]); four = acl("B7-acl-after-always", MAIN)
raw("B8-read-after-always", FIND, wait=10)
say(f"FACT B: the access list changed after Deny: {one != two}, after Allow: {two != three}, after Always Allow: {three != four}")
sec("lock-keychain", MAIN); clear(); acl("B9-acl-locked", MAIN)
raw("B10-locked-and-allowed", FIND, steps=[(6, "type", PW)])

say("\n## C. Always Allow pressed in a dialog whose read has given up")
fresh(); item(MAIN, "another app"); one = acl("C1-acl-before", MAIN)
raw("C2-ignored", FIND, wait=8); later("C3", (1, "always", PW)).wait(); time.sleep(3)
say(f"FACT C: the access list changed: {one != acl('C3-acl-after', MAIN)}"); clear(); raw("C4-read", FIND, wait=10)
fresh(); clear(); say("done")
