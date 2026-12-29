# v1kill.sh <copy> <v2> <npm>: is a message still handled when the daemon is killed just after taking it, or during its turn?
. t/v1desk0.sh
ouro() { command ouro "$@"; }
heard() { python3 -c 'import json,sys
S=[json.loads(l) for l in open("../w/model.jsonl")]
r=[d for d in S if d["role"]=="user" and sys.argv[1] in d["text"]]
print("   ",sys.argv[1],"was in",len(r),"model requests; as the newest job in",sum(d.get("job")==sys.argv[1] for d in r),"; in the shared inbox:",end=" ",flush=True)' "$1"; grep -rl "$1" "$B/state" 2>/dev/null | grep -v "nerves\|/logs/" | sed "s|$B/||" | tr '\n' ' ' | cut -c1-400; echo; }
up_() { for i in $(seq 60); do sleep 1; python3 t/say.py "$A" own "CHATUP" 2>/dev/null | grep -q "BACK: HEARD" && break; done; echo "   chat back after $i tries"; }
n=0
for wait in 0 0.2 0.5 1 3 6; do n=$((n+1)); J=JOBM$(echo ABCDEFGH | cut -c$n); [ $n -gt 3 ] && P="SLOW 30 $J" || P="$J"
  systemctl --user reset-failed ouro 2>/dev/null; T=60 run ouro stop | tail -2 | head -1; sleep 2; rm -f "$B/state/job-in-daemon"; T=200 run ouro up --no-repair >/dev/null; up_
  before "job inside the daemon, daemon killed $wait s after taking $J"; job "$P"; sleep $wait; ps_; kill -9 "$(systemctl --user show ouro -p MainPID --value)"; up_; ps_; S=$(date +%s)
  [ $n = 6 ] && { for i in $(seq 20); do sleep 10; heard $J | grep -q "in 2 model" && break; done; echo "   $(($(date +%s)-S)) s later, nothing else sent:"; heard $J; } || { sleep 5; heard $J; job "JOBO$(echo ABCDEFGH | cut -c$n)"; sleep 8; heard $J; }; done
which_
