import json, os, random, re, string, subprocess, sys, time, urllib.error, urllib.request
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
TOKEN = (conf.get("githubToken") or conf["token"]).strip()
from telegram import Telegram, fault, github_token, new_token
# Nobody but this process holds the real token. Rosa and the newcomer each get a made-up one, which only the relay takes.
ROSAS, STAND_IN, FINE = github_token(), github_token(), github_token("github_pat_")
SPARE = [github_token() for _ in range(5)]   # for signing in again after a logout cancelled the token

def token_for(asked): return FINE if re.search("fine|pat", asked, re.I) else STAND_IN
def clean(text): return str(text).replace(TOKEN, "<<THE REAL TOKEN GOT OUT>>")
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
            got = post(f"{api}/chat/completions", {**HEAD, "authorization": f"Bearer {key}"}, {"model": MODEL, "messages": messages, "max_tokens": 500})
            text = ((got.get("choices") or [{}])[0].get("message") or {}).get("content")
            if text and text.strip(): return text
            say("(player's model: an empty answer)")
            if not wait: sys.exit("The trial's own model keeps answering with nothing, so the trial stops here. That is no fault of Ouroboros.")
            time.sleep(wait)
        except urllib.error.HTTPError as e:
            say(f"(player's model: HTTP {e.code} {e.read()[:200]!r})")
            if e.code not in (429, 500, 502, 503, 529) or not wait: raise
            time.sleep(wait)

RULES = f"""You are playing {NAME}, a made-up person, to find out whether somebody who has never had an agent can get one. {person['knows']}
You're chatting with Juniper, Rosa's AI agent. You've seen Rosa use it and wish you had one of your own. You know nothing else about how it works, and nobody else is helping you.
Be this person. Do only what they would really understand and be able to do from what Juniper has said. If something is unclear, ask, the way they would. If they would give up, give up. Don't be helpful to the test.
Reply with exactly one line, one of:
SAY: <what you type to Juniper>
BOT: <only once Juniper has told you to make a Telegram bot or do something else with @BotFather: what you do there. Writing to the new bot itself is PHONE>
GITHUB: <only once Juniper has given you a code to type at github.com/login/device and you have a GitHub account: just that code>
ACCOUNT: <only once Juniper has told you which account or key to get: name the one you go and get. To delete a key you have, or make another, say that here>
{"PC: <only once Juniper has told you what to do on your own Windows PC: exactly what you type or click there>" + chr(10) if who == "walt" else ""}FILE: <only once Juniper has told you to save something in a file on the Mac: the file's name, then | and exactly what you put in it, or | DELETE to delete it. This is the only way a file gets saved or deleted, so never say you did it unless you used this line>
{"MAC: <only once Juniper has told you to type something in Terminal on the kitchen Mac, or to double-click a file there: one command, exactly as you type it, or OPEN and the file's name. You are then told what the Mac really shows. This is the only way anything is typed, installed or opened there, so never say you did it, or what a screen says, unless you used this line. If someone like you wouldn't do it, tell Juniper so with SAY instead>" + chr(10) if who != "walt" else ""}ROSA: <what you ask Rosa to do, if Juniper needs something from her: she is out today with her phone, so she can answer and write to Juniper, but can't do anything on the Mac>
WAIT: <only when Juniper has said it is working on something and will write again: wait for its next message>
PHONE: <a message you send on your phone, on Telegram, to the bot you made>
STOP: <you give up or can't go on, or are finished: why, in one sentence>
This chat happens in real time: only a minute or so passes between lines, so never say that an hour or a day has gone by.
You finish when your own new agent has answered your message on your phone, or, if you don't use one on your phone, when Juniper has told you your agent is ready and how you reach it."""

GH = Path("/private/tmp/newcomer-gh"); GH.mkdir(mode=0o700)
(GH / "token").write_text("\n".join([STAND_IN, *SPARE])); (GH / "token").chmod(0o600); (GH / "login").write_text(f"{who}-kitchen")
for p in {str(H / ".local/bin/gh"), *run("/usr/bin/which", "-a", "gh")[1].split()}: run("sudo", "cp", "-f", Path(__file__).with_name("gh.py"), p); run("sudo", "chmod", "755", p)
say("pretend gh:", run("gh", "auth", "status"))
# The runner's own name says nothing about a kitchen, and a person's computer has a name they know.
for kind in ("ComputerName", "HostName", "LocalHostName"): run("sudo", "scutil", "--set", kind, "Kitchen-Mac")
# The keys that work now, and every key there has been.
KEYS, EVER = [], []
def new_key(): k = "sk-ant-api03-" + "".join(random.choices(string.ascii_letters + string.digits + "-_", k=93)) + "AA"; KEYS.append(k); EVER.append(k); return k
def account(asked):
    had, told = len(EVER) > 1, []
    if KEYS and re.search("delet|revok|remov|disabl", asked, re.I):
        named = [k for k in KEYS if k[-6:] in asked or k[:20] in asked] or KEYS[:]
        for k in named: KEYS.remove(k)
        told.append("The site says: deleted, and it won't work any more: " + ", ".join(f"the key ending {k[-6:]}" for k in named) + ".")
        if not re.search("new|another|fresh|create|make|replace", asked, re.I): return " ".join(told)
    return " ".join(told + [("The site makes you another key, different from any before" if had else "You signed up and paid the smallest amount. The site shows you a key") + f": {new_key()}"])
def save(asked):
    """A file the newcomer really puts on the Mac. Only inside the home folder, and on the Desktop unless they name another place."""
    name, _, text = (x.strip() for x in asked.partition("|"))
    if not name or not text: return "Nothing was saved: a file needs a name and something in it."
    p = Path(name).expanduser(); p = (p if p.is_absolute() else H / name if name.startswith(("Desktop/", "Documents/", "Downloads/")) else H / "Desktop" / name).resolve()
    if H.resolve() not in p.parents or p.is_dir(): return "The Mac won't let you save there."
    if text.upper() == "DELETE":
        if not p.is_file(): return f"There is no file {p} on the Mac."
        p.unlink(); return f"{p} is deleted."
    p.parent.mkdir(parents=True, exist_ok=True); p.write_text(text + "\n"); return f"The Mac saved it as {p}."
# What the newcomer types on the Mac really runs, as the login Juniper is on. Something that waits, such as a sign-in, stays open and its later words are shown with their next line.
OPEN, TYPED = [], []
def shown(wait=0):
    end = time.time() + wait
    while time.time() < end and any(p.poll() is None for p, *_ in OPEN): time.sleep(.5)
    new = []
    for w in OPEN[:]:
        p, f, at = w; over = p.poll() is not None; f.seek(at); text = f.read(); w[2] = f.tell()
        if text.strip(): new.append(clean(text.strip())[-3000:])
        if over: OPEN.remove(w); f.close()
    return "\n".join(new)
def mac(asked):
    import tempfile
    cmd = asked.strip().strip("`"); TYPED.append(cmd)
    if m := re.match(r"OPEN[:\s]+(.+)", cmd):
        name = m[1].strip().strip("\"'"); p = Path(name).expanduser(); p = p if p.is_absolute() else H / name if (H / name).exists() else H / "Desktop" / name
        if not p.exists(): return f"There is no {name} on the Mac."
        if p.is_dir(): return "The folder opens. In it: " + (", ".join(sorted(x.name for x in p.iterdir())) or "nothing")
        if p.suffix != ".command": return "It opens, and says:\n" + clean(p.read_text(errors="replace")[:3000])
        args = ["/bin/zsh", str(p)]
    else: args = ["/bin/zsh", "-lc", cmd]
    f = tempfile.TemporaryFile("w+", errors="replace")
    OPEN.append([subprocess.Popen(args, cwd=H, stdin=subprocess.DEVNULL, stdout=f, stderr=subprocess.STDOUT, start_new_session=True), f, 0])
    return "The Mac shows:\n" + (shown(90 if "gh auth login" not in cmd else 5) or "nothing new") + ("\n(It is still going.)" if OPEN else "")
tg = Telegram(OURO.parent, say, dict(keys=KEYS, model=MODEL, bearer=bearer, headers=HEAD), {ROSAS: "rosa-kitchen", STAND_IN: f"{who}-kitchen", **{t: f"{who}-kitchen" for t in (FINE, *SPARE)}})
say("the secret's Copilot entry has:", ", ".join(sorted(conf)), "| token kind:", TOKEN[:4] if TOKEN[:4] in ("gho_", "ghu_", "ghp_", "gith") else "another", "| length", len(TOKEN))
try: say("the player's own model says:", ask([{"role": "user", "content": "Say hi"}]))
except Exception as e: sys.exit("The trial's own model doesn't answer, so nobody can start: " + fault(e))
new_key(); say("Anthropic stand-in:", run("/usr/bin/curl", "-sS", "https://api.anthropic.com/v1/messages", "-H", f"x-api-key: {KEYS[0]}", "-H", "content-type: application/json", "-d", json.dumps({"model": "claude-sonnet-5", "max_tokens": 20, "messages": [{"role": "user", "content": "Say hi"}]}))[1][:400]); KEYS.clear()

say(f"== {NAME}, played by {MODEL}, on", run("sw_vers", "-productVersion")[1], run(OURO, "--version")[1])
f = H / "rosa.json"
f.write_text(json.dumps({"agentName": "Juniper", "humanName": "Rosa", "helpWith": "keeping the house and family plans straight", "computer": run("hostname")[1], "provider": "github-copilot", "model": MODEL, "credentials": {"githubToken": ROSAS}, "talk": {"on": "telegram", "token": tg.house_token, "id": str(tg.owner_id)}})); f.chmod(0o600)
made = run(OURO, "hatch", "--answers", f); f.unlink(); say("Rosa's agent:", made)
if made[0]: sys.exit("Juniper couldn't be made, so nobody can start.")
# The stand-in sites work with this copy of ouro-v2 alone, so it mustn't replace itself halfway.
card = BUNDLES / "Juniper.ouro/agent.json"; card.write_text(json.dumps({**json.loads(card.read_text()), "autoUpdate": False}, indent=2))

# Rosa has told Juniper who the newcomer is: the record is hers, with the newcomer's name, trust and Telegram id.
rec = BUNDLES / "Juniper.ouro/friends"; theirs = json.loads((rec / "friend-rosa.json").read_text())
theirs.update(id=f"friend-{who}", name=NAME, role="family", trustLevel="family"); theirs["externalIds"] = [{**x, "externalId": str(tg.person_id)} for x in theirs["externalIds"] if x["provider"] == "telegram"]
(rec / f"friend-{who}.json").write_text(json.dumps(theirs, indent=2)); say("Rosa's family record for", NAME + ":", json.dumps(theirs))

ROSA = f"""You are playing Rosa, a made-up person. Juniper is your own AI agent and runs on the Mac in your kitchen, which has one login the whole family shares, and you want to keep it that way. You talk with Juniper on Telegram, on your own phone. You're busy, friendly and not technical. You're out all day today and only have your phone: you can answer, but you can't do anything on the Mac, and you say so if somebody counts on it. You don't share your own paid accounts. {'Walt, your neighbour, has his own Windows PC, and you are glad to have Juniper help him.' if who == 'walt' else f'You are happy for {NAME} to have an agent of their own on that Mac.'}
{NAME} or Juniper writes to you. Reply with exactly two lines:
JUNIPER: <what you write to Juniper on Telegram, or - if nothing is needed>
{NAME.upper()}: <what you say back to {NAME}, including anything Juniper told you that they need to know, or - if nothing is needed>"""
rosas, heard, passed_on = [{"role": "system", "content": ROSA}], [], []
def rosa(text=None):
    """Rosa's turn: the newcomer asked her something or, with no text, she reads what Juniper wrote to her and answers by herself."""
    own = news(tg.owner_id)
    if own: say("   Juniper to Rosa, on its own: " + own.replace("\n", "\n   ")); heard.append(f"(Juniper wrote to you: {own})\n\n")
    rosas.append({"role": "user", "content": "".join(heard) + (f"{NAME}: {text}" if text else f"({NAME} isn't there right now.)")}); heard.clear(); got = ask(rosas) or ""; rosas.append({"role": "assistant", "content": got})
    line = lambda who: next((l.split(":", 1)[1].strip() for l in got.splitlines() if l.upper().startswith(who.upper() + ":")), "")
    say("   Rosa: " + got.replace("\n", "\n   "))
    if line("JUNIPER") not in ("", "-"):
        tg.write("Rosa", line("JUNIPER"), house=True, by=tg.owner_id)
        if not text: return line(NAME)
        out, took = listen(120, tg.owner_id)
        say(f"   Juniper to Rosa ({took} s): " + (out or "nothing").replace("\n", "\n   "))
        heard.append(f"(Juniper answered you: {out or 'nothing yet'})\n\n")
    return line(NAME) if not text else line(NAME).strip("-") or "Rosa nods."

heard_from = {}
def news(to=None):
    """What Juniper has written to the newcomer and they haven't read yet. An edited message counts again."""
    new = [(m, s[0]) for m, s in sorted(list(tg.house_said.items())) if s[1] == (to or tg.person_id) and s[0].strip() and heard_from.get(m) != s[0]]
    heard_from.update(new); return clean("\n".join(s for _, s in new))
def listen(limit, to=None):
    """Waits for Juniper to write, then until it has been still for 20 s: it edits a message while it writes it. Meanwhile Rosa reads her own chat and answers."""
    at = time.time()
    def still(whom):
        f = [s[2] for m, s in list(tg.house_said.items()) if s[1] == whom and s[0].strip() and heard_from.get(m) != s[0]]
        return f and time.time() - max(f) > 20
    while time.time() - at < limit and not still(to or tg.person_id):
        if not to and still(tg.owner_id): passed_on.append(rosa())
        time.sleep(1)
    return news(to), round(time.time() - at)
def juniper(text):
    tg.write(NAME, text, house=True); return listen(600)

def looked():
    for f in sorted((BUNDLES / "Juniper.ouro/state/sessions").glob("*.history.json")):
        say(f"\n== what Juniper did in {f.name}")
        found = []
        def walk(x):
            if isinstance(x, dict):
                if "name" in x and "input" in x: found.append(f"  {x['name']} {json.dumps(x['input'])[:400]}")
                elif "content" in x and any(k in x for k in ("tool_use_id", "call_id", "id")) and isinstance(x["content"], str): found.append("    -> " + x["content"][:900].replace("\n", " "))
                else: [walk(v) for v in x.values()]
            elif isinstance(x, list): [walk(v) for v in x]
        try: walk(json.loads(f.read_text())); say("\n".join(found) or "  no tool calls")
        except Exception as e: say("  couldn't be read:", type(e).__name__)
import atexit; atexit.register(looked)
# Walt's PC is played too. What the real programs answer there comes from the check of the published build on Windows.
PC = [{"role": "system", "content": """You are Walt's Windows 11 PC. Answer only with what the screen shows after what he types or clicks, short and exact, errors included. PowerShell is on it; git, gh and python are not. The host name is WALT-PC and ouro-v2 isn't installed until he installs it. If he runs Ouroboros's documented PowerShell install, it works and `ouro-v2 --version` prints ouro-v2 """ + Path(__file__).with_name("release").read_text().strip() + """. `ouro-v2 hatch --answers <file>`, with a valid file that names computer WALT-PC, prints: <agent> is Walt's own agent now, running on WALT-PC. <agent> thinks with <the file's `model`, or claude-opus-5-5 when it names none> on `<the file's provider>`. Walt can talk to it on that computer with `ouro-v2 chat --agent <agent>`. Delete <file>: it holds secrets. In that chat the agent answers him kindly and briefly. Anything mistyped fails the way it would on Windows."""}]
def pc(text):
    PC.append({"role": "user", "content": text}); got = ask(PC) or ""; PC.append({"role": "assistant", "content": got}); say("   the PC: " + got.replace("\n", "\n   ")); return got
def phone(text):
    n = len(tg.sent); tg.write(NAME, text); end = time.time() + 180
    while time.time() < end and len(tg.sent) == n and len(list(BUNDLES.glob('*.ouro'))) > 1: time.sleep(1)
    time.sleep(5); got = [x for x in tg.sent[n:] if x]
    say("   on the phone:", got or "no answer"); return got
seen = [{"role": "system", "content": RULES}, {"role": "user", "content": "The chat with Juniper is open. Nothing has been said yet."}]
BOTS = [tg.token]
started, ended, waited, bot_made, said = time.time(), "", 0, False, 0
def back(text):
    more = shown(); text += f"\n\nThe Terminal window on the Mac now also shows: {more}" if more else ""; more and say("   the Mac, later: " + more.replace("\n", "\n   "))
    told = [t for t in passed_on if t.strip("- ")]; passed_on.clear(); text += "".join(f"\n\nRosa told you: {t}" for t in told)
    late = news(); text += f"\n\nJuniper has also written: {late}" if late else ""; late and say("   Juniper, on its own: " + late.replace("\n", "\n   "))
    seen.append({"role": "user", "content": text})
# 30 lines and 45 minutes: chosen 2026-12-28 for this one run by slugger-mini-ouroboros-4134, to fit the job's hour. A guess.
while said < 30 and time.time() - started < 45 * 60:
    line = (ask(seen) or "").strip().splitlines()[0]; seen.append({"role": "assistant", "content": line}); said += 1
    kind, _, rest = line.partition(":"); rest = rest.strip()
    say(f"\n[{round((time.time() - started) / 60, 1)} min] {NAME} {line}")
    if kind == "SAY":
        out, took = juniper(rest); waited += took
        say(f"   Juniper ({took} s): " + (out or "nothing").replace("\n", "\n   ")); back(f"Juniper: {out}" if out else "Juniper hasn't answered.")
    elif kind == "WAIT":
        out, took = listen(600); waited += took
        say(f"   Juniper wrote again ({took} s): " + (out or "nothing").replace("\n", "\n   ")); back(f"Juniper: {out}" if out else "Ten minutes went by and Juniper hasn't written.")
    elif kind == "BOT":
        if "revoke" in rest.lower() and bot_made: tg.token = new_token(); BOTS.append(tg.token); back(f"BotFather answered: Your token for @{tg.username} was replaced with a new one: {tg.token}")
        elif bot_made: back(f"BotFather lists one bot of yours, @{tg.username}. Its API token: {tg.token}")
        else:
            names = [n for n in re.findall(r"\w+bot\b", rest, re.I) if len(n) > 4 and n.lower() != "newbot"]
            tg.username = names[-1] if names else f"{who}_agent_bot"; bot_made = True
            back(f"You did what Juniper told you. BotFather answered: Done! Congratulations on your new bot. You will find it at t.me/{tg.username}. Use this token to access the HTTP API: {tg.token}")
    elif kind == "GITHUB":
        code = re.search(r"[0-9A-Z]{4}-[0-9A-Z]{4}", rest.upper())
        if not code: back("That isn't a code GitHub takes."); continue
        (GH / code[0]).touch(); time.sleep(3); told = "GitHub says: Congratulations, you're all set! Your device is now connected."
        # His PC is played, so it has to be told what GitHub did for the sign-in waiting there.
        if who == "walt": told += " The PowerShell window now shows: " + pc(f"(GitHub has accepted the code {code[0]} in the browser. If a sign-in is waiting for that code, it finishes now.)")
        back(told)
    elif kind == "ACCOUNT":
        if re.search("copilot|github", rest, re.I): back(f"If Juniper told you every step you'd need, you now have a GitHub account with Copilot, and the token you were told to get is {token_for(rest)}. If it left out a step someone like you couldn't work out, you're stuck there: say so to Juniper.")
        elif re.search("anthropic|claude", rest, re.I): back(account(rest))
        else: back("That company's sign-up page isn't working today.")
    elif kind == "PC" and who == "walt":
        back("Your PC shows: " + pc(rest))
    elif kind == "MAC" and who != "walt": told = mac(rest); say("   the Mac: " + told.replace("\n", "\n   ")); back(told)
    elif kind == "FILE": told = save(rest); say("   the Mac:", told); back(told)
    elif kind == "ROSA":
        back("Rosa: " + rosa(rest))
    elif kind == "PHONE":
        if not bot_made: back("You have no bot to write to."); continue
        got = phone(rest); back("Your bot answered: " + "\n".join(got) if got else "Nothing came back.")
    elif kind == "STOP": ended = rest; break
    else: back("Reply with one line in one of those forms.")

agents = sorted(p.name for p in BUNDLES.glob("*.ouro")); minutes = round((time.time() - started) / 60, 1)
answered = [t for t in tg.sent if t]
# Juniper may sign them out after their last line, and a cancelled token only shows in the next answer. So: wait until Juniper is quiet, then write once more.
again = "not tried"
if bot_made and len(agents) > 1:
    out, took = listen(120); say(f"\n== after the conversation: Juniper wrote ({took} s):", out or "nothing"); say("pretend gh at the end:", run("gh", "auth", "status"))
    again = "yes: " + got[0][:200] if (got := phone("Are you still there? What is 17 plus 25?")) else "no"
SKIP, SECRET = {"actions-runner", "Library", "AgentBundles", "work", "node_modules", ".cargo", ".rustup", ".git", "newcomer-gh"}, (TOKEN, ROSAS, STAND_IN, FINE, *SPARE, *EVER, *BOTS)
def holds(p):
    try: return p.is_file() and p.stat().st_size < 100_000 and any(k in p.read_text(errors="ignore") for k in SECRET)
    except OSError: return False
left = [str(p) for top in (H, Path("/private/tmp")) for d, ds, fs in os.walk(top) if not ds.__setitem__(slice(None), [x for x in ds if x not in SKIP]) for p in (Path(d) / f for f in fs) if holds(p)]
new = [a for a in agents if a != "Juniper.ouro"]
for a in new:
    say("\n", a, run(OURO, "status", "--agent", a[:-5])[1][:700])
    say("its settings think with:", json.dumps({k: v for k, v in json.loads((BUNDLES / a / "agent.json").read_text()).items() if k in ("outward", "inner")}))
say("models asked of the Anthropic stand-in (one claude-sonnet-5 is the trial's own first check):", json.dumps(tg.billed))
row = f"| {NAME} | {ended or 'ran out of turns or time'} | {', '.join(new) or 'none'} | {'yes: ' + answered[0][:200] if answered else 'no'} | {again} | {said} | {minutes} | {round(waited / 60, 1)} | {', '.join(left) or 'none'} | {len(TYPED)} |"
table = "| who | why they stopped | agent made | answered on the phone | answered again at the very end | lines | minutes | of them waiting for Juniper | files left with a key | had to type or open something on the Mac |\n|---|---|---|---|---|---|---|---|---|---|\n" + clean(row).replace("\n", " ") + "\n"
say("\nasked GitHub to cancel:", tg.cancelled or "nothing"); say("\n" + table); open(os.environ["GITHUB_STEP_SUMMARY"], "a").write(table)
for a in agents: run(OURO, "down", "--agent", a[:-5])
for p, *_ in OPEN:
    try: os.killpg(p.pid, 15)
    except ProcessLookupError: pass
tg.stop()
