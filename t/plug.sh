# plug.sh <copy> <v2> <npm>: a plugin named while the daemon runs (#3699), and the instructions text (#3790)
. t/lib.sh; model; use $1 $2 $3; keys; A=p$1; bundle $A; cred $A >/dev/null; run ouro up --agent $A | tail -1; J="$B/agent.json"
names() { python3 - "$J" "$@" <<'P'
import json,sys; p=sys.argv[1]; d=json.load(open(p)); d["plugins"]=sys.argv[2:]; json.dump(d,open(p,"w"),indent=1); print("plugins =",sys.argv[2:])
P
}
ask() { s=$(date +%s%N 2>/dev/null); echo "[$(date +%T)] ask $1"; T=60 run ouro msg --to $A --why test "CALL $1 ${2:-{\}}" | grep -v '^\$' | cut -c1-${C:-700}; echo "[$(date +%T)] answered"; }
skills() { ask list_skills '{}' | grep -io 'answered\|exit [0-9]*\|[^.]*plain-language[^.]*\|[^.]*no-such[^.]*\.[^.]*\|[^.]*crew[^.]*' | cut -c1-500; }
echo "--- before"; ask list_skills '{}'
echo "--- name a real one, daemon running"; names plain-language; skills; for i in 1 2 3 4; do sleep 8; skills; done; C=300 ask load_skill '{"name":"plain-language"}'
echo "--- take it out"; names; skills; C=300 ask load_skill '{"name":"plain-language"}'
echo "--- a name that isn't there, with a real one"; names plain-language no-such-plugin; skills; sleep 12; skills; run ouro doctor --agent $A | grep -i plugin; ask sense_status '{}' | grep -io '[^.]*plugin[^.]*' | head -5
echo "--- control: restart"; run ouro restart --agent $A | tail -2; [ "$(pidof_ $A)" = none ] && run ouro up --agent $A | tail -1; run ouro stop --agent $A >/dev/null; run ouro up --agent $A | tail -1; skills; sleep 10; skills
echo "--- GitHub unreachable while naming another, then back"; echo "127.0.0.1 github.com codeload.github.com" | sudo tee -a /etc/hosts >/dev/null; names plain-language crew; skills; sleep 15; skills; run ouro doctor --agent $A | grep -i plugin | cut -c1-500
sudo sed -i.bak '/github.com codeload/d' /etc/hosts; for i in 1 2 3 4 5 6 7 8; do sleep 15; skills; done
echo "--- instructions text, turn by turn"; python3 - <<'P'
import json,re
r=[json.loads(l) for l in open("../w/model.jsonl")][-1]; s=r["system"]; print("system text",len(s),"characters")
for w in ("count","caught","by hand","let it through","change what","the proof"):
    for m in re.finditer(w,s): print(w,"|",s[max(0,m.start()-160):m.end()+160].replace("\n"," "))
P
cp ../w/model.jsonl ../w/$1-model.jsonl; run ouro stop --agent $A | tail -1; which_
