# v1later.sh <copy> <v2> <npm>: once the idle worker has been unloaded, where does the next job run?
export SAMEHOME=1; . t/lib.sh; use "$1" "$2" "$3"; export V1=1; model; A=v1$1; B="$HOME/AgentBundles/$A.ouro"
export XDG_RUNTIME_DIR="/run/user/$(id -u)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus"
eval "$(sed '/^python3 -c .import json; print/,$d' t/v1jobs.sh | sed 's/for d in n if d\["job"\]/for d in n if d.get("job")/')"
ps_; for i in $(seq 54); do pgrep -f '[a]gent-entry.js' >/dev/null || break; sleep 12; done
before "the idle worker is gone, or 11 minutes passed"; ps_
job "SLOW 15 JOBNINE CALL find_tools {\"query\": \"desk\"}"; upto JOBNINE; ps_; T=60 run python3 t/say.py "$A" own "CHATNINE" | grep BACK; ps_; watch 4; asked JOBNINE
job "JOBTEN CALL desk_status {}"; upto JOBTEN; watch 2; asked JOBTEN
python3 -c 'import json
for l in open("../w/model.jsonl"):
  d=json.loads(l)
  if d.get("job") in ("JOBNINE","JOBTEN"): print("  ",d["job"],d["role"],repr(d["text"][:300]))'
which_
