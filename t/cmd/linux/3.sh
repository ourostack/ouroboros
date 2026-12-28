. t/lib.sh; use new $NEWV $NEWN; B=$HOME/AgentBundles/ada.ouro
cat ../w/model.out; curl -s http://127.0.0.1:$PORT/models | head -c 300; cat /tmp/ouro-v2-answer-*/*; tail -5 ../w/model.jsonl | cut -c1-500
ouro-v2 help --json | python3 -c '
import json,sys
d=json.load(sys.stdin); d=d.get("data",d); d=d.get("commands",d)
for c in d:
    if c["name"].split()[0] in("up","auth","hatch","restart","down","run-turn","doctor","sessions","mcp"): print(c["name"],"|",[" ".join(str(v)[:150] for k,v in a.items() if k in("name","flag","description","help","type")) for a in c["args"]],"|",str(c.get("examples") or c.get("example"))[:400]); print()
'
find $B/state -maxdepth 2 | head -60
run ouro-v2 doctor --bundle $B
run ouro auth --agent ada --provider github-copilot </dev/null
