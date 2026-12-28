# a2b.sh <copy> <v2> <npm>: two made-up agents add each other by card while running, then one writes to the other (#3631)
. t/lib.sh; pkill -f t/model.py; sleep 1; rm -f ../w/model.jsonl*; model; use $1 $2 $3; N=$1
if [ "${1#n}" != "$1" ]; then hosts api.telegram.org >/dev/null; python3 t/patch.py "$HOME"/.local/bin/ouro-v2 "$HOME"/.local/bin/sense-* >/dev/null; fi
keys; X=ax$N; Y=ay$N; pids() { launchctl list | grep "v2.a[xy]$N.*a2a"; }
for A in $X $Y; do bundle $A; cred $A; run ouro up --agent $A | tail -1; run ouro connect a2a --agent $A </dev/null | tail -3; done
card() { cat $HOME/AgentBundles/$1.ouro/agent.json | python3 -c 'import json,sys;print("http://%s/.well-known/agent-card.json"%json.load(sys.stdin)["senses"]["a2a"]["listen"])'; }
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
    if any(w in n for w in ("send_message",)): print(json.dumps(f)[:2600])
P
echo "--- onboard, no restart"; run ouro a2a onboard --agent $X --card-url $(card $Y) --trust friend </dev/null; run ouro a2a onboard --agent $Y --card-url $(card $X) --trust friend </dev/null; pids
cat $HOME/AgentBundles/$X.ouro/state/senses/a2a/peers.json; run ouro friend list --agent $X; ls $B/friends; F=$(grep -l "did:key" $HOME/AgentBundles/$X.ouro/friends/*.json | head -1); echo "friend file $F"; cat $F; ID=$(basename "$F" .json)
echo "id=$ID x=$X y=$Y" > ../w/$N.pair
did() { ouro a2a card --agent $1 | grep -o 'did:key:[A-Za-z0-9]*' | head -1; }; DX=$(did $X); DY=$(did $Y); [ "$DY" ] || { DY=$(grep -ho 'did:key:[A-Za-z0-9]*' $HOME/AgentBundles/$X.ouro/friends/*.json | head -1); DX=$(grep -ho 'did:key:[A-Za-z0-9]*' $HOME/AgentBundles/$Y.ouro/friends/*.json | head -1); }; echo "x=$DX y=$DY"
ask $X 'CALL send_message {"sense":"a2a","conversation_id":"'$DY'","text":"PING one from x"}'; sleep 45; show; pids
echo "--- by did, no address"; run ouro a2a onboard --agent $X --did did:key:z6MkhaXgBZDvotDkL5257faiztiGiC2QtKLGpbnnEGta2doK --name Quill </dev/null; cat $HOME/AgentBundles/$X.ouro/state/senses/a2a/peers.json
echo "--- logs"; for A in $X $Y; do ls $HOME/AgentBundles/$A.ouro/state $HOME/AgentBundles/$A.ouro/state/senses/a2a; done; tail -5 $HOME/AgentBundles/$X.ouro/state/senses/a2a/log | cut -c1-400; for A in $X $Y; do run ouro stop --agent $A | tail -1; for l in $(launchctl list | awk '/bot.ouro.v2.'$A'/{print $3}'); do launchctl bootout gui/$(id -u)/$l; done; done; which_
