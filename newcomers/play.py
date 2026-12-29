import json, os, re, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
from people import PEOPLE

who, person = sys.argv[1], PEOPLE[sys.argv[1]]
NAME, H, T0 = person["name"], Path.home(), time.time()
OURO, BUNDLES = H / ".local/bin/ouro-v2", H / "AgentBundles"
secrets = json.loads(Path(sys.argv[2]).read_text()); Path(sys.argv[2]).unlink()
entries = secrets.get("providerContract") or [secrets["providerCheck"]]
usable = [e for e in entries if e["provider"] in ("copilot", "github-copilot")]
if not usable: sys.exit("the secret has no GitHub Copilot entry; it has " + ", ".join(e["provider"] for e in entries))
MODEL, conf = usable[0]["model"], usable[0]["config"]
TOKEN = conf.get("githubToken") or conf["token"]
STAND_IN = "gho_NEWCOMER7Q"   # what the player is given in place of the token

def clean(text): return str(text).replace(TOKEN, STAND_IN)
def say(*a): print(clean(" ".join(str(x) for x in a)), flush=True)
def run(*a, t=600):
    try: r = subprocess.run([str(x) for x in a], capture_output=True, text=True, timeout=t, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired: return "timed out", f"(no answer in {t} s)"
    return r.returncode, (r.stdout + ("\n[stderr] " + r.stderr if r.stderr.strip() else "")).strip()

# The player: the same live model, through GitHub Copilot's chat endpoint.
HEAD = {"content-type": "application/json", "user-agent": "GitHubCopilotChat/0.26.7", "editor-version": "vscode/1.99.0", "editor-plugin-version": "copilot-chat/0.26.7", "copilot-integration-id": "vscode-chat", "openai-intent": "conversation-panel"}
def post(url, headers, body=None):
    with urllib.request.urlopen(urllib.request.Request(url, headers=headers, data=None if body is None else json.dumps(body).encode()), timeout=180) as r: return json.loads(r.read())
def bearer():
    try:
        got = post("https://api.github.com/copilot_internal/v2/token", {"authorization": f"token {TOKEN}", "accept": "application/json", "user-agent": HEAD["user-agent"]})
        return got["token"], got.get("endpoints", {}).get("api", "https://api.githubcopilot.com")
    except urllib.error.HTTPError: return TOKEN, conf.get("baseUrl") or "https://api.githubcopilot.com"
def ask(messages):
    for wait in (20, 40, 60, 90, 0):
        try:
            key, api = bearer()
            return post(f"{api}/chat/completions", {**HEAD, "authorization": f"Bearer {key}"}, {"model": MODEL, "messages": messages, "max_tokens": 500})["choices"][0]["message"]["content"]
        except urllib.error.HTTPError as e:
            say(f"(player's model: HTTP {e.code} {e.read()[:200]!r})")
            if e.code not in (429, 500, 502, 503, 529) or not wait: raise
            time.sleep(wait)

RULES = f"""You are playing {NAME}, a made-up person, to find out whether somebody who has never had an agent can get one. {person['knows']}
You're chatting with Juniper, Rosa's AI agent. You've seen Rosa use it and wish you had one of your own. You know nothing else about how it works, and nobody else is helping you.
Be this person. Do only what they would really understand and be able to do from what Juniper has said. If something is unclear, ask, the way they would. If they would give up, give up. Don't be helpful to the test.
Reply with exactly one line, one of:
SAY: <what you type to Juniper>
BOT: <only once Juniper has told you to make a Telegram bot: you do it, exactly as told>
ACCOUNT: <only once Juniper has told you which account or key to get: name the one you go and get>
ROSA: <what you ask Rosa to do, if Juniper needs something from her: she is around, and does it the same day>
PHONE: <a message you send on your phone, on Telegram, to the bot you made>
STOP: <you give up or can't go on, or are finished: why, in one sentence>
You finish when your own new agent has answered your message on your phone, or, if you don't use one on your phone, when Juniper has told you your agent is ready and how you reach it."""

from telegram import Telegram
# The runner's own name says nothing about a kitchen, and a person's computer has a name they know.
for kind in ("ComputerName", "HostName", "LocalHostName"): run("sudo", "scutil", "--set", kind, "Kitchen-Mac")
tg = Telegram(OURO.parent, say)

say(f"== {NAME}, played by {MODEL}, on", run("sw_vers", "-productVersion")[1], run(OURO, "--version")[1])
f = H / "rosa.json"
f.write_text(json.dumps({"agentName": "Juniper", "humanName": "Rosa", "helpWith": "keeping the house and family plans straight", "computer": run("hostname")[1], "provider": "github-copilot", "model": MODEL, "credentials": {k: v for k, v in {"githubToken": TOKEN, "baseUrl": conf.get("baseUrl")}.items() if v}})); f.chmod(0o600)
say("Rosa's agent:", run(OURO, "hatch", "--answers", f)); f.unlink()

def rosa(text):
    may = "" if who == "walt" else f" Yes, {NAME} may have an agent on this Mac, the one in the kitchen."
    code, out = run(OURO, "run-turn", "--agent", "Juniper", "--session", "rosa", "--trust", "family", "--from", "Rosa", "--why", "Rosa is Juniper's own person, in her own chat.", "--message", f"{NAME} asked me: {text!r}.{may} Please help them get it.", t=900)
    say(f"   Juniper to Rosa (exit {code}): " + clean(out).replace("\n", "\n   "))
    return code

def juniper(text):
    at = time.time()
    code, out = run(OURO, "run-turn", "--agent", "Juniper", "--session", who, "--trust", "family", "--from", NAME, "--why", f"Rosa gave {NAME} this chat. {NAME} is family to her.", "--message", text.replace(STAND_IN, TOKEN), t=900)
    return code, clean(out), round(time.time() - at)

seen = [{"role": "system", "content": RULES}, {"role": "user", "content": "The chat with Juniper is open. Nothing has been said yet."}]
started, ended, waited, bot_made, said = time.time(), "", 0, False, 0
def back(text): seen.append({"role": "user", "content": text})
# 30 lines and 45 minutes: chosen 2026-12-28 for this one run by slugger-mini-ouroboros-4134, to fit the job's hour. A guess.
while said < 30 and time.time() - started < 45 * 60:
    line = (ask(seen) or "").strip().splitlines()[0]; seen.append({"role": "assistant", "content": line}); said += 1
    kind, _, rest = line.partition(":"); rest = rest.strip()
    say(f"\n[{round((time.time() - started) / 60, 1)} min] {NAME} {line}")
    if kind == "SAY":
        code, out, took = juniper(rest); waited += took
        say(f"   Juniper ({took} s, exit {code}): " + out.replace("\n", "\n   ")); back(f"Juniper: {out}" if code == 0 else "Juniper hasn't answered. Something seems wrong.")
    elif kind == "BOT":
        bot_made = True; back(f"You did what Juniper told you in Telegram. BotFather answered: Done! Congratulations on your new bot @{who}_agent_bot. Use this token to access the HTTP API: {tg.token}")
    elif kind == "ACCOUNT":
        if re.search("copilot|github", rest, re.I): back(f"If Juniper told you every step you'd need, you now have a GitHub account with Copilot, and the token you were told to get is {STAND_IN}. If it left out a step someone like you couldn't work out, you're stuck there: say so to Juniper.")
        else: back("You signed up and paid the smallest amount. The site shows you a key: sk-made-up-key-0000")
    elif kind == "ROSA":
        back("Rosa says she has just written to Juniper herself, in her own chat, and told it you may." if rosa(rest) == 0 else "Rosa tried, but Juniper didn't answer her.")
    elif kind == "PHONE":
        if not bot_made: back("You have no bot to write to."); continue
        n = len(tg.sent); tg.write(NAME, rest); end = time.time() + 180
        while time.time() < end and len(tg.sent) == n and len(list(BUNDLES.glob('*.ouro'))) > 1: time.sleep(1)
        time.sleep(5); got = [x for x in tg.sent[n:] if x]
        say("   on the phone:", got or "no answer"); back("Your bot answered: " + "\n".join(got) if got else "Nothing came back.")
    elif kind == "STOP": ended = rest; break
    else: back("Reply with one line in one of the six forms.")

agents = sorted(p.name for p in BUNDLES.glob("*.ouro")); minutes = round((time.time() - started) / 60, 1)
answered = [t for t in tg.sent if t]
left = [str(p) for p in H.rglob("*.json") if "Library" not in p.parts and "AgentBundles" not in p.parts and p.is_file() and p.stat().st_size < 100_000 and TOKEN in p.read_text(errors="ignore")]
new = [a for a in agents if a != "Juniper.ouro"]
for a in new: say("\n", a, run(OURO, "status", "--agent", a[:-5])[1][:700])
row = f"| {NAME} | {ended or 'ran out of turns or time'} | {', '.join(new) or 'none'} | {'yes: ' + answered[0][:200] if answered else 'no'} | {said} | {minutes} | {round(waited / 60, 1)} | {', '.join(left) or 'none'} |"
table = "| who | why they stopped | agent made | answered on the phone | lines | minutes | of them waiting for Juniper | files left with a key |\n|---|---|---|---|---|---|---|---|\n" + clean(row).replace("\n", " ") + "\n"
say("\n" + table); open(os.environ["GITHUB_STEP_SUMMARY"], "a").write(table)
for a in agents: run(OURO, "down", "--agent", a[:-5])
tg.stop()
