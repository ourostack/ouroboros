"""ouro on a locked keychain, with a keychain made for this run: the release, then the fix."""
import json, os, pathlib, re, signal, subprocess, sys, time
T = pathlib.Path(os.environ["RUNNER_TEMP"]); SHOTS = T / "shots"; SHOTS.mkdir(exist_ok=True)
REL = T / "rel/node_modules/@ouro.bot/cli"; FIX = T / "new/node_modules/@ouro.bot/cli"
KC = T / "made-up.keychain-db"; PW = "made-up"; IDF = pathlib.Path.home() / ".ouro-cli/a2a/client-identity.json"
hide = []
def say(*a):
    t = " ".join(map(str, a))
    for h in hide: t = t.replace(h, "<KEY>")
    print(t, flush=True)
def sec(*a): return subprocess.run(["security", *a], capture_output=True, text=True, timeout=30)
def procs(what): return [l for l in subprocess.run(["ps", "-axo", "pid,etime,command"], capture_output=True, text=True).stdout.splitlines() if re.search(what, l)]
def run(cmd, wait, shot=None):
    t = time.time(); p = subprocess.Popen(list(map(str, cmd)), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True)
    if shot:
        time.sleep(3); subprocess.run(["screencapture", "-x", str(SHOTS / f"{shot}-during.png")])
    try: out = p.communicate(timeout=wait)[0].strip(); code = p.returncode
    except subprocess.TimeoutExpired: os.killpg(p.pid, signal.SIGKILL); p.communicate(); out, code = "", "NO ANSWER"
    took = round(time.time() - t, 1); time.sleep(2)
    if shot: subprocess.run(["screencapture", "-x", str(SHOTS / f"{shot}-after.png")])
    say(f"  exit {code} after {took} s: {out[-900:]}"); say("  security still running:", procs(r"security find-generic") or "none", "| SecurityAgent:", procs("SecurityAgent.app") or "none")
    return code, out
def ident(root, *a, **k): return run(["node", root / "dist/heart/daemon/ouro-entry.js", "a2a", "identity", *a, "--json"], **{"wait": 100, **k})
def did(out): m = re.search(r"did:key:\w+", out); return m and m[0]
say("made-up keychain", sec("create-keychain", "-p", PW, str(KC)).returncode); sec("set-keychain-settings", str(KC)); sec("default-keychain", "-s", str(KC)); sec("list-keychains", "-s", str(KC)); sec("unlock-keychain", "-p", PW, str(KC))
say(sec("default-keychain").stdout, sec("list-keychains").stdout)
lock = lambda: say("  locked:", sec("lock-keychain", str(KC)).returncode); unlock = lambda: say("  unlocked:", sec("unlock-keychain", "-p", PW, str(KC)).returncode)
say("## unlocked, first use, fix"); code, out = ident(FIX); mine = did(out); before = IDF.read_bytes(); say("FACT identity file holds no key:", b'"seed"' not in before)
say("## unlocked again, fix"); say("FACT same DID unlocked:", did(ident(FIX)[1]) == mine)

(T / "win.swift").write_text("""import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as! [[String: Any]]
for w in all { let o = w["kCGWindowOwnerName"] as? String ?? ""; if o.contains("Security") || o.contains("coreauth") || o.contains("authd") { print(o, w["kCGWindowOwnerPID"] ?? "", "layer", w["kCGWindowLayer"] ?? "", "onscreen", w["kCGWindowIsOnscreen"] ?? 0, w["kCGWindowBounds"] ?? "") } }""")
(T / "status.swift").write_text("""import Security
var k: SecKeychain?; SecKeychainCopyDefault(&k); var s: SecKeychainStatus = 0; let r = SecKeychainGetStatus(k, &s); print("rc", r, "unlocked", s & 1)""")
subprocess.run(["swiftc", "-suppress-warnings", "-o", str(T / "win"), str(T / "win.swift")]); subprocess.run(["swiftc", "-suppress-warnings", "-o", str(T / "status"), str(T / "status.swift")])
def dialogs(when):
    out = subprocess.run([str(T / "win")], capture_output=True, text=True).stdout.strip().splitlines()
    say(f"DIALOGS {when}:", len([l for l in out if "onscreen 1" in l]), "on screen of", len(out), "|", "; ".join(out)[:700], "| agents:", procs("SecurityAgent") or "none")
def snap(name): subprocess.run(["screencapture", "-x", str(SHOTS / f"{name}.png")])
JXA = "ObjC.import('Security'); var k = Ref(); $.SecKeychainCopyDefault(k); var s = Ref(); var r = $.SecKeychainGetStatus(k[0], s); 'rc ' + r + ' unlocked ' + (s[0] & 1)"
def ask(name, cmd):
    t = time.time()
    try: r = subprocess.run(cmd, capture_output=True, text=True, timeout=10); out = f"exit {r.returncode} {(r.stdout + r.stderr).strip()[:200]}"
    except subprocess.TimeoutExpired: out = "NO ANSWER in 10 s"
    say(f"ASK {name}: {out} ({round(time.time() - t, 2)} s)"); time.sleep(1)
dialogs("before anything is locked")
for state in ("unlocked", "locked"):
    if state == "locked": lock()
    say(f"## asking whether it is {state}, without a dialog")
    ask("GetStatus", [str(T / "status")]); dialogs("after GetStatus"); ask("GetStatus by osascript", ["osascript", "-l", "JavaScript", "-e", JXA]); dialogs("after osascript")
say("## locked, sealed copy there, FIX, first dialog of the run"); code, out = ident(FIX, shot="1-fix-copy"); say("FACT same DID from the sealed copy:", did(out) == mine, "| identity file unchanged:", IDF.read_bytes() == before); dialogs("after one read given up")
for n in (2, 3): ident(FIX); dialogs(f"after {n} reads given up")
snap("2-three-reads")
sealed = [p for p in pathlib.Path.home().rglob("vault-unlock-sealed/*") if p.is_file()]
for p in sealed: p.rename(T / p.name)
say("## locked, no sealed copy, FIX"); code, out = ident(FIX, shot="3-fix-none"); say("FACT failed with the reason:", code not in (0, "NO ANSWER") and "did not respond" in out, "| no new key:", IDF.read_bytes() == before)
for p in sealed: (T / p.name).rename(p)
unlock(); time.sleep(3); dialogs("3 s after unlocking"); snap("4-unlocked")
say("## unlocked after, fix"); say("FACT same DID after unlocking:", did(ident(FIX)[1]) == mine)
say("## the item gone, sealed copy there, locked, FIX"); say("  deleted:", sec("delete-generic-password", "-s", "bot.ouro.a2a", "-a", "default").returncode); lock()
code, out = ident(FIX); say("FACT same DID, item gone and locked:", did(out) == mine, "| did not hang:", code == 0)
unlock(); say("FACT put back once unlocked:", did(ident(FIX)[1]) == mine and sec("find-generic-password", "-s", "bot.ouro.a2a", "-a", "default").returncode == 0)
say("## first run on a locked keychain, nothing saved, FIX"); keep = IDF.read_bytes(); sec("delete-generic-password", "-s", "bot.ouro.a2a", "-a", "default"); IDF.unlink(); lock()
code, out = ident(FIX); say("FACT nothing made while locked:", code not in (0, "NO ANSWER") and not IDF.exists(), "| says why:", "did not respond" in out)
say("## the same, RELEASE"); code, out = ident(REL, wait=70); say("FACT release, first run locked:", code, "| file made:", IDF.exists())
unlock(); say("  item landed anyway:", sec("find-generic-password", "-s", "bot.ouro.a2a", "-a", "default").returncode == 0)
js = "const v=require(process.argv[1]+'/dist/repertoire/vault-unlock.js');const c={agentName:'madeup',email:'madeup@example.test',serverUrl:'https://vault.example.test'};const at=()=>Date.now();const go=()=>{const t=at();try{const r=v.readVaultUnlockSecret(c);console.log('read ok',r.secret==='Made-up-secret-1!',at()-t,'ms')}catch(e){console.log('ERROR',e.message,at()-t,'ms')}};if(process.argv[2]==='store'){const t=at();try{v.storeVaultUnlockSecret(c,'Made-up-secret-1!');console.log('stored')}catch(e){console.log('ERROR',e.message,at()-t,'ms')}}else{go();if(process.argv[2]==='thrice'){go();go()}}"
say("## vault unlock secret, save while locked, FIX"); lock(); run(["node", "-e", js, FIX, "store"], 60)
unlock(); say("## saved and read unlocked, FIX"); run(["node", "-e", js, FIX, "store"], 60); run(["node", "-e", js, FIX, "read"], 60)
lock(); say("## read three times in one process while locked, FIX"); run(["node", "-e", js, FIX, "thrice"], 100); dialogs("at the end"); snap("5-end")
unlock(); say("## and unlocked"); run(["node", "-e", js, FIX, "read"], 60)
