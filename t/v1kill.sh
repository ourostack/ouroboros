# v1kill.sh <copy> <v2> <npm>: is a message still handled when the daemon is killed just after taking it, or during its turn?
. t/v1desk0.sh
ouro() { command ouro "$@"; }
heard() { python3 -c 'import json,sys
S=[json.loads(l) for l in open("../w/model.jsonl")]
r=[d for d in S if d["role"]=="user" and sys.argv[1] in d["text"]]
print("   ",sys.argv[1],"was in",len(r),"model requests; as the newest job in",sum(d.get("job")==sys.argv[1] for d in r),"; in the shared inbox:",end=" ",flush=True)' "$1"; grep -rl "$1" "$B/state" 2>/dev/null | grep -v "nerves\|/logs/" | sed "s|$B/||" | tr '\n' ' ' | cut -c1-400; echo; }
echo "Desk tools:"; python3 -c 'import json
S=[json.loads(l) for l in open("../w/model.jsonl")]
print("   ",[d["tools"] for d in S if d.get("job")=="JOBELEVEN"][-1])
print("   ",[d["text"] for d in S if d.get("job")=="JOBELEVEN" and d["role"]=="tool"][0][:900])'
up_() { for i in $(seq 60); do sleep 1; python3 t/say.py "$A" own "CHATUP" 2>/dev/null | grep -q "BACK: HEARD" && break; done; echo "   chat back after $i tries"; }
n=0
for wait in 0 0 0 0.3 0.3 0.3 5 5; do n=$((n+1)); J=JOBK$(echo ABCDEFGH | cut -c$n); [ $wait = 5 ] && P="SLOW 30 $J" || P="$J"
  before "killed $wait s after the message was accepted: $J"; job "$P"; sleep $wait; kill -9 "$(systemctl --user show ouro -p MainPID --value)"; systemctl --user reset-failed ouro 2>/dev/null; up_; sleep 25; heard $J; job "JOBN$(echo ABCDEFGH | cut -c$n)"; sleep 8; heard $J; heard JOBN$(echo ABCDEFGH | cut -c$n); systemctl --user reset-failed ouro 2>/dev/null; done
which_
