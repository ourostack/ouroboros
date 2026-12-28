# a2b.sh <copy> <v2> <npm>: two made-up agents add each other by card while running, then one writes to the other (#3631)
. t/lib.sh; pkill -f t/model.py; sleep 1; rm -f ../w/model.jsonl*; model; use $1 $2 $3; N=$1
if [ "${1#n}" != "$1" ]; then hosts api.telegram.org >/dev/null; python3 t/patch.py "$HOME"/.local/bin/ouro-v2 "$HOME"/.local/bin/sense-* >/dev/null; fi
keys; X=ax$N; Y=ay$N; pids() { launchctl list | grep "v2.a[xy]$N.*a2a"; }
for A in $X $Y; do bundle $A; cred $A; run ouro up --agent $A | tail -1; run ouro connect a2a --agent $A </dev/null | tail -3; done
card() { cat $HOME/AgentBundles/$1.ouro/agent.json | python3 -c 'import json,sys;print("http://%s/.well-known/agent-card.json"%json.load(sys.stdin)["a2a"]["listen"])'; }
show() { python3 - <<'P'
import json
for l in open("../w/model.jsonl"):
    d=json.loads(l); print("  model got", d["role"], ":", d["text"][-500:].replace("\n"," / "))
P
}
ask() { T=120 run ouro msg --to $1 --why test "$2" | cut -c1-900; }
pids; echo "--- hello, and the tools"; ask $X hello; python3 - <<'P'
import json
for t in json.load(open("../w/model.jsonl.tools")):
    f=t.get("function",t); n=f.get("name","")
    if any(w in n for w in ("a2a","agent","message","send","friend","tell","reach")): print(json.dumps(f)[:1800])
P
echo "--- onboard, no restart"; run ouro a2a onboard --agent $X --card-url $(card $Y) --trust friend </dev/null; run ouro a2a onboard --agent $Y --card-url $(card $X) --trust friend </dev/null; pids
cat $HOME/AgentBundles/$X.ouro/state/senses/a2a/peers.json; run ouro friend list --agent $X; ls $B/friends; F=$(grep -l "did:key" $HOME/AgentBundles/$X.ouro/friends/*.json | head -1); echo "friend file $F"; cat $F; ID=$(basename "$F" .json)
echo "id=$ID x=$X y=$Y" > ../w/$N.pair
for t in '{"friendId":"'$ID'","channel":"a2a","content":"PING one from x"}' '{"to":"'$Y'","content":"PING two from x","message":"PING two from x"}'; do ask $X "CALL send_message $t"; done; sleep 40; show; pids
echo "--- logs"; for A in $X $Y; do ls $HOME/AgentBundles/$A.ouro/state $HOME/AgentBundles/$A.ouro/state/senses/a2a; done; which_
