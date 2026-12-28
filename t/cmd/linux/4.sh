. t/lib.sh; model; use new $NEWV $NEWN; B=$HOME/AgentBundles/ada.ouro
ouro-v2 help --json | python3 -c '
import json,sys
d=json.load(sys.stdin); d=d.get("data",d); d=d.get("commands",d)
for c in d:
    if c["name"].split()[0] in("up","auth","doctor","senses","connect-messages","run-turn","models"): print(c["usage"]); [print("   ",f["name"],f["description"]) for f in c["flags"]]
'
which secret-tool gnome-keyring-daemon dbus-run-session; loginctl list-users; systemctl --user status 2>&1 | head -5
run ouro-v2 auth --provider github-copilot --bundle $B --store < $HOME/cred.json
run ouro-v2 auth --provider github-copilot --bundle $B --check
