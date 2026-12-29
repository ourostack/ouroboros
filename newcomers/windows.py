"""Walt, made up, gets an agent on a Windows machine with the published build. The model is live; his agent holds only a made-up token."""
import json, os, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
from telegram import Telegram, github_token
secret = Path(sys.argv[2]); s = json.loads(secret.read_text(encoding="utf-8-sig")); secret.unlink()
e = next(e for e in s.get("providerContract") or [s["providerCheck"]] if e["provider"] in ("copilot", "github-copilot"))
MODEL, conf = e["model"], e["config"]; TOKEN = conf.get("githubToken") or conf["token"]
def bearer():
    try:
        with urllib.request.urlopen(urllib.request.Request("https://api.github.com/copilot_internal/v2/token", headers={"authorization": f"token {TOKEN}", "accept": "application/json", "user-agent": "GitHubCopilotChat/0.26.7"}), timeout=60) as r: got = json.loads(r.read())
        return got["token"], got.get("endpoints", {}).get("api", "https://api.githubcopilot.com")
    except urllib.error.HTTPError: return TOKEN, conf.get("baseUrl") or "https://api.githubcopilot.com"
def say(*a): print(" ".join(map(str, a)).replace(TOKEN, "<<THE REAL TOKEN GOT OUT>>"), flush=True)
bin_dir = Path(sys.argv[1]).resolve(); ouro = bin_dir / "ouro-v2.exe"; walts = github_token()
tg = Telegram(bin_dir, say, dict(key="k", model=MODEL, bearer=bearer, headers={}), {walts: "walt-home"})
def run(*a, t=600):
    at = time.time(); r = subprocess.run([str(ouro), *a], capture_output=True, text=True, encoding="utf-8", timeout=t, stdin=subprocess.DEVNULL)
    say(f"\n== ouro-v2 {a[0]} (exit {r.returncode}, {round(time.time() - at)} s)\n{(r.stdout + r.stderr).strip()[-1500:]}"); return r.returncode, r.stdout
host = subprocess.run(["hostname"], capture_output=True, text=True).stdout.strip()
f = Path.home() / "walt.json"; f.write_text(json.dumps({"agentName": "Clover", "humanName": "Walt", "helpWith": "letters and appointments", "computer": host, "provider": "github-copilot", "model": MODEL, "credentials": {"githubToken": walts}}))
run("--version"); made, _ = run("hatch", "--answers", str(f)); again, _ = run("hatch", "--answers", str(f)); f.unlink(); run("status", "--agent", "Clover")
talk, words = run("run-turn", "--agent", "Clover", "--session", "walt", "--trust", "family", "--from", "Walt", "--message", "Hello, it's Walt. What did I say I want help with?")
def holds(p):
    try: return p.is_file() and p.stat().st_size < 1_000_000 and walts.encode() in p.read_bytes()
    except OSError: return False   # a socket, or a file the running agent has locked
left = [str(p) for p in (Path.home() / "AgentBundles").rglob("*") if holds(p)]
say("\nfiles in his agent's folder that hold the key in the clear:", left or "none"); run("down", "--agent", "Clover"); tg.stop()
ok = not made and not again and not talk and ("letter" in words.lower() or "appointment" in words.lower())
say("\nasked GitHub to cancel:", tg.cancelled or "nothing", "\nPASS" if ok else "\nFAIL"); sys.exit(not ok)
