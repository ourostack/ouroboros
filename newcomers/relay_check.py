"""No real token and no model here: does the published build reach the stand-in GitHub, and does a request to cancel a token stay on this machine?"""
import json, subprocess, sys, urllib.error, urllib.request
from pathlib import Path
from telegram import Telegram, WINDOWS, github_token
bin_dir = Path(sys.argv[1]).resolve(); rosa, nora = github_token(), github_token(); known = {rosa: "rosa-kitchen", nora: "nora-kitchen"}
asked = []
def bearer(): asked.append(1); return "not-a-real-token", "https://api.githubcopilot.com"   # stays unreal: GitHub itself refuses it
tg = Telegram(bin_dir, print, dict(keys=["k"], model="m", bearer=bearer, headers={}), known)
# The trial itself needs the real sites while this machine sends their names to the stand-in.
from telegram import REAL, fault
reached = True
for site in (f"https://{h}/" + ("zen" if h == "api.github.com" else "models") for h in REAL):
    try: print(site, urllib.request.urlopen(site, timeout=60).status)
    except urllib.error.HTTPError as e: print(site, e.code, "from the real site")
    except Exception as e: reached = False; print(site, "NOT REACHED:", fault(e))
host = subprocess.run(["hostname"], capture_output=True, text=True).stdout.strip()
f = Path("a.json"); f.write_text(json.dumps({"agentName": "Clover", "humanName": "Walt", "helpWith": "letters", "computer": host, "provider": "github-copilot", "model": "claude-opus-5.5", "credentials": {"githubToken": rosa}}))
r = subprocess.run([str(bin_dir / ("ouro-v2" + ".exe" * WINDOWS)), "hatch", "--answers", str(f), "--json"], capture_output=True, text=True, timeout=300); f.unlink()
print("hatch:", r.returncode, (r.stdout + r.stderr)[-700:]); print("the relay carried", len(asked), "model requests")
curl = ["curl", "-sS", *(["-k"] if WINDOWS else []), "-w", " HTTP %{http_code}"]
def call(*a): return subprocess.run([*curl, *a], capture_output=True, text=True).stdout
print(call("https://api.github.com/user", "-H", f"authorization: Bearer {nora}"))
print(call("-X", "POST", "https://api.github.com/credentials/revoke", "-H", "content-type: application/json", "-d", json.dumps({"credentials": [nora]})))
print(after := call("https://api.github.com/user", "-H", f"authorization: Bearer {nora}"))
tg.stop(); ok = reached and asked and tg.cancelled == ["nora-kitchen"] and "401" in after
print("PASS" if ok else "FAIL"); sys.exit(not ok)
