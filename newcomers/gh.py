#!/usr/bin/env python3
"""A pretend `gh` on this Mac: signing in works once the newcomer has typed the code it shows. Its token is the trial's."""
import os, random, sys, time
from pathlib import Path
a, home = sys.argv[1:], Path(os.environ.get("GH_CONFIG_DIR") or Path.home() / ".config/gh")
trial, mine = Path("/private/tmp/newcomer-gh"), home / "hosts.yml"
def out(t, code=0, to=sys.stdout): print(t, file=to, flush=True); sys.exit(code)
def signed_in():
    if not mine.exists(): out("You are not logged into any GitHub hosts. To log in, run: gh auth login", 1, sys.stderr)
    return next(l.split(": ", 1)[1] for l in mine.read_text().splitlines() if "oauth_token" in l)
def keep(token):
    home.mkdir(parents=True, exist_ok=True); mine.write_text(f"github.com:\n    oauth_token: {token}\n"); mine.chmod(0o600)
if a[:1] in (["--version"], ["version"]): out("gh version 2.83.2 (2025-12-10)")
if a[:2] == ["auth", "login"]:
    if "--help" in a: out("Log in with `gh auth login --hostname github.com --web`: it shows a one-time code to type at https://github.com/login/device.")
    if "--with-token" in a: keep(sys.stdin.read().strip()); sys.exit()
    code = "-".join("".join(random.choices("0123456789ABCDEF", k=4)) for _ in range(2))
    print(f"! First copy your one-time code: {code}\nOpen this URL to continue in your web browser: https://github.com/login/device", file=sys.stderr, flush=True)
    end = time.time() + 900   # GitHub's own codes last 900 seconds
    while time.time() < end:
        if (trial / code).exists(): keep((trial / "token").read_text()); out(f"✓ Authentication complete.\n✓ Logged in as {(trial / 'login').read_text()}", 0, sys.stderr)
        time.sleep(1)
    out("failed to authenticate via web browser: This 'device_code' has expired.", 1, sys.stderr)
if a[:2] == ["auth", "token"]: out(signed_in())
if a[:2] == ["auth", "status"]: signed_in(); out(f"github.com\n  ✓ Logged in to github.com account {(trial / 'login').read_text()} ({mine})")
if a[:2] == ["auth", "logout"]: mine.unlink(missing_ok=True); sys.exit()
if a[:2] == ["api", "user"]: signed_in(); out((trial / "login").read_text() if "-q" in a or "--jq" in a else '{"login": "%s"}' % (trial / "login").read_text())
out("gh: this Mac can't reach that part of GitHub", 1, sys.stderr)
