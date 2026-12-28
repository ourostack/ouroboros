# v1later.sh <copy> <v2> <npm>: a job that uses Desk on a daemon that has just started, with a chat during it
export SAMEHOME=1; . t/lib.sh; use "$1" "$2" "$3"; pkill -f t/model.py; sleep 1; export V1=1; model; A=v1$1; B="$HOME/AgentBundles/$A.ouro"
export XDG_RUNTIME_DIR="/run/user/$(id -u)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus"
eval "$(sed '/^python3 -c .import json; print/,$d' t/v1jobs.sh | sed 's/for d in n if d\["job"\]/for d in n if d.get("job")/')"
