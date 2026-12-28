# a2a.sh <copy> <v2> <npm>: ouro connect a2a (#3616) and ouro a2a onboard (#3631), two made-up agents on one Mac
. t/lib.sh; model; use $1 $2 $3; N=${1#?}
if [ "${1#n}" != "$1" ]; then hosts api.telegram.org >/dev/null; python3 t/patch.py "$HOME"/.local/bin/ouro-v2 "$HOME"/.local/bin/sense-* >/dev/null; fi
keys; myjobs() { launchctl list | grep "bot.ouro.v2.a[ab]$1"; ls $HOME/Library/LaunchAgents 2>/dev/null | grep "v2.a[ab]$1"; }
for A in aa$1 ab$1; do bundle $A; cred $A; run ouro up --agent $A | tail -1; done
say() { T=90 run ouro msg --to $1 --why test "$2" | sed '1d' | cut -c1-${C:-900}; }
echo "--- connect"; run ouro connect a2a --agent aa$1 </dev/null; run ouro connect a2a --agent ab$1 </dev/null; myjobs $1; for A in aa$1 ab$1; do grep -A3 a2a $HOME/AgentBundles/$A.ouro/agent.json; done
echo "--- again, and another port"; run ouro connect a2a --agent aa$1 </dev/null | tail -8; run ouro connect a2a --agent aa$1 --port 18899 </dev/null | tail -8; python3 -m http.server 18900 --bind 127.0.0.1 >/dev/null 2>&1 & H=$!; sleep 1; run ouro connect a2a --agent aa$1 --port 18900 </dev/null | tail -4; run ouro connect a2a --agent aa$1 --host 203.0.113.9 </dev/null | tail -4; kill $H
echo "--- cards"; run ouro a2a card --agent aa$1; run ouro a2a card --agent ab$1; for A in aa$1 ab$1; do P=$(ouro a2a card --agent $A --json 2>/dev/null | grep -o 'http[^"]*agent-card[^"]*' | head -1); [ "$P" ] || P=$(ouro connect a2a --agent $A </dev/null 2>&1 | grep -o 'http[^ ]*card[^ ]*' | head -1); P=${P%.}; echo "card of $A: $P"; eval "U${A:1:1}=$P"; done
echo "--- before onboarding"; python3 - <<'P'
import json; t=[json.loads(l) for l in open("../w/model.jsonl")][-1]["tools"]; print("tools:",[x for x in t if "a2a" in x or "agent" in x or "message" in x or "send" in x or "friend" in x])
P
[ "$Ub" ] && { echo "--- bad cards"; run ouro a2a onboard --agent aa$1 --card-url http://127.0.0.1:9/nothing; echo '{"name":"nodid","url":"http://127.0.0.1:18901/","version":"1","skills":[],"capabilities":{}}' > nodid.json; python3 -m http.server 18901 --bind 127.0.0.1 >/dev/null 2>&1 & H=$!; sleep 1; run ouro a2a onboard --agent aa$1 --card-url http://127.0.0.1:18901/nodid.json; kill $H; run ouro friend list --agent aa$1
echo "--- onboard, no restart"; run ouro a2a onboard --agent aa$1 --card-url $Ub --trust friend; run ouro a2a onboard --agent ab$1 --card-url $Ua --trust friend; cat $HOME/AgentBundles/aa$1.ouro/state/senses/a2a/peers.json; run ouro friend list --agent aa$1; run ouro friend list --agent ab$1; }
echo "a=$Ua b=$Ub" > ../w/$1.cards; which_
