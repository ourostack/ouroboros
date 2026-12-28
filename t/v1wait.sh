# v1wait.sh <copy> <v2> <npm>: a job that calls a Desk tool; then every process of the service is killed during a job, and nothing else is sent: when is that job done?
. t/v1desk0.sh
ouro() { command ouro "$@"; }
heard() { python3 -c 'import json,sys
S=[json.loads(l) for l in open("../w/model.jsonl")]
r=[d for d in S if d["role"]=="user" and sys.argv[1] in d["text"]]
print("   ",sys.argv[1],"was in",len(r),"model requests; as the newest job in",sum(d.get("job")==sys.argv[1] for d in r),"; in the shared inbox:",end=" ",flush=True)' "$1"; grep -rl "$1" "$B/state" 2>/dev/null | grep -v "nerves\|/logs/" | sed "s|$B/||" | tr '\n' ' ' | cut -c1-400; echo; }
up_() { for i in $(seq 60); do sleep 1; python3 t/say.py "$A" own "CHATUP" 2>/dev/null | grep -q "BACK: HEARD" && break; done; echo "   chat back after $i tries"; }
n() { python3 -c 'import json,sys
print(sum(d["role"]=="user" and sys.argv[1] in d["text"] for d in map(json.loads,open("../w/model.jsonl"))))' "$1"; }
job "SLOW 15 JOBDESK CALL find_tools {\"query\": \"desk status\"} CALL mcp__desk__desk_status {}"; sleep 3; ps_; T=60 run python3 t/say.py "$A" own "CHATDESK" | grep BACK; sleep 25; ps_
python3 -c 'import json
for d in map(json.loads,open("../w/model.jsonl")):
  if d.get("job")=="JOBDESK": print("  ",d["role"],repr(d["text"][:400]))'
before "every process of the service killed during a job"; job "SLOW 30 JOBCUT"; sleep 6; ps_; echo "   requests with it before: $(n JOBCUT)"; systemctl --user kill -s KILL ouro; up_; ps_; K=$(date +%s)
for i in $(seq 65); do sleep 10; [ "$(n JOBCUT)" -gt 1 ] && break; done; echo "   $(($(date +%s)-K)) s later, requests with it: $(n JOBCUT)"; heard JOBCUT; ps_
[ "$(n JOBCUT)" -gt 1 ] || { job "JOBNUDGE"; sleep 10; echo "after another message:"; heard JOBCUT; heard JOBNUDGE; }
which_
