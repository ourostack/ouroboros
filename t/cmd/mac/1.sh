bash t/setup.sh v2-2.0.33 0.1.0-alpha.3340; export PATH="$HOME/.local/bin:$PATH"
ouro-v2 help --json | python3 -c '
import json,sys
d=json.load(sys.stdin); d=d.get("data",d)
def walk(c):
    for k in ("commands","catalog"):
        if isinstance(c,dict) and k in c: return c[k]
    return c
for c in walk(d):
    if isinstance(c,dict) and any(w in str(c.get("name","")) for w in ("up","auth","senses","hatch","restart","down","run-turn","doctor","mind")): print(json.dumps(c)[:3500]); print()
'
