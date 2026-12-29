# v1later.sh <copy> <v2> <npm>: a job that uses Desk on a daemon that has just started, with a chat during it
export SAMEHOME=1; . t/lib.sh; use "$1" "$2" "$3"; pkill -f t/model.py; sleep 1; export V1=1; model; A=v1$1; B="$HOME/AgentBundles/$A.ouro"
export XDG_RUNTIME_DIR="/run/user/$(id -u)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus"
eval "$(sed '/^python3 -c .import json; print/,$d' t/v1jobs.sh | sed 's/for d in n if d\["job"\]/for d in n if d.get("job")/')"
T=60 run ouro stop | tail -2; sleep 3; rm -f "$B/state/job-in-daemon"; T=200 run ouro up --no-repair | tail -2; ps_
job "SLOW 15 JOBTWELVE CALL find_tools {\"query\": \"desk status\"} CALL mcp__desk__desk_status {} CALL mcp__desk__desk_search {\"query\": \"anything\"} CALL mcp__desk__desk_status {}"; upto JOBTWELVE; ps_; T=60 run python3 t/say.py "$A" own "CHATTWELVE" | grep BACK; ps_; watch 5; kids | head -8; asked JOBTWELVE
python3 -c 'import json
S=[json.loads(l) for l in open("../w/model.jsonl")]
for d in S:
  if d.get("job")=="JOBTWELVE": print("  ",d["role"],repr(d["text"][:260]))
for j in ("JOBFIVE","JOBSIX","JOBFOUR","JOBTWO","JOBTHREE"):
  r=[d for d in S if d.get("job")==j]; print(j,[(round(d["at"]-r[0]["at"]),d["role"]) for d in r])'
which_
