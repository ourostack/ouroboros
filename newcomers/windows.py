"""Walt, made up, gets an agent on a Windows machine with the published build. The model is live; his agent holds only a made-up token."""
import json, os, random, shutil, string, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
from telegram import Telegram, github_token
secret = Path(sys.argv[2]); s = json.loads(secret.read_text(encoding="utf-8-sig")); secret.unlink()
e = next(e for e in s.get("providerContract") or [s["providerCheck"]] if e["provider"] in ("copilot", "github-copilot"))
MODEL, conf = e["model"], e["config"]; TOKEN = conf.get("githubToken") or conf["token"]
HEAD = {"content-type": "application/json", "user-agent": "GitHubCopilotChat/0.26.7", "editor-version": "vscode/1.99.0", "editor-plugin-version": "copilot-chat/0.26.7", "copilot-integration-id": "vscode-chat", "openai-intent": "conversation-panel"}
def bearer():
    try:
        with urllib.request.urlopen(urllib.request.Request("https://api.github.com/copilot_internal/v2/token", headers={"authorization": f"token {TOKEN}", "accept": "application/json", "user-agent": "GitHubCopilotChat/0.26.7"}), timeout=60) as r: got = json.loads(r.read())
        return got["token"], got.get("endpoints", {}).get("api", "https://api.githubcopilot.com")
    except urllib.error.HTTPError: return TOKEN, conf.get("baseUrl") or "https://api.githubcopilot.com"
def say(*a): print(" ".join(map(str, a)).replace(TOKEN, "<<THE REAL TOKEN GOT OUT>>"), flush=True)
bin_dir = Path.home() / ".local/bin"; shutil.copytree(Path(sys.argv[1]), bin_dir, dirs_exist_ok=True); ouro = bin_dir / "ouro-v2.exe"; walts = "sk-ant-api03-" + "".join(random.choices(string.ascii_letters + string.digits + "-_", k=93)) + "AA"
tg = Telegram(bin_dir, say, dict(key=walts, model=MODEL, bearer=bearer, headers=HEAD), {})
def run(*a, t=600):
    at = time.time(); r = subprocess.run([str(ouro), *a], capture_output=True, text=True, encoding="utf-8", timeout=t, stdin=subprocess.DEVNULL)
    say(f"\n== ouro-v2 {a[0]} (exit {r.returncode}, {round(time.time() - at)} s)\n{(r.stdout + r.stderr).strip()[-1500:]}"); return r.returncode, r.stdout
# Word for word what Juniper told Walt to paste in https://github.com/ourostack/ouroboros/actions/runs/52614522138, in the PowerShell that comes with Windows.
PASTED = r"""$key = Read-Host "Paste your API key"
$file = "$HOME\bertie-answers.json"
$answers = [ordered]@{
  agentName = "Bertie"
  humanName = "Walt"
  helpWith = "writing letters, to the council, the bank, that sort of thing, and keeping track of my doctor's and dentist's appointments so I don't forget them"
  computer = (hostname)
  provider = "anthropic"
  credentials = @{ apiKey = $key }
}
$answers | ConvertTo-Json | Set-Content $file
& "$HOME\.local\bin\ouro-v2.exe" hatch --answers $file --json
"""
ENDS = r"""Remove-Item "$HOME\bertie-answers.json"
Remove-Variable key
"""
script = Path("pasted.ps1"); script.write_text("$PSVersionTable.PSVersion.ToString()\n" + PASTED + "\"exit $LASTEXITCODE\"\n(Get-Acl $file).Access | ForEach-Object { \"who may read the answers: $($_.IdentityReference) $($_.FileSystemRights)\" }\n" + ENDS)
r = subprocess.run(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script)], input=walts + "\n", capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=900)
say(f"== what he pasted (exit {r.returncode})\n" + (r.stdout + r.stderr).replace(walts, "<his key>")); made = "exit 0" not in r.stdout
say("answers file gone:", not (Path.home() / "bertie-answers.json").exists())
if made: say("\nFAIL"); sys.exit(1)
say("his agent thinks with:", json.dumps({k: v for k, v in json.loads((Path.home() / "AgentBundles/Bertie.ouro/agent.json").read_text(encoding="utf-8")).items() if k in ("outward", "inner")}))
run("--version"); run("status", "--agent", "Bertie")
talk, words = run("run-turn", "--agent", "Bertie", "--session", "walt", "--trust", "family", "--from", "Walt", "--message", "Hello Bertie, it's Walt. What did I say I want help with?")
def holds(p):
    try: return p.is_file() and p.stat().st_size < 1_000_000 and walts.encode() in p.read_bytes()
    except OSError: return False   # a socket, or a file the running agent has locked
left = [str(p) for p in (Path.home() / "AgentBundles").rglob("*") if holds(p)]
say("\nfiles in his agent's folder that hold the key in the clear:", left or "none"); run("down", "--agent", "Bertie"); tg.stop()
ok = not made and not talk and ("letter" in words.lower() or "appointment" in words.lower())
say("\nasked GitHub to cancel:", tg.cancelled or "nothing", "\nPASS" if ok else "\nFAIL"); sys.exit(not ok)
