# v1.sh <copy> <v2 tag> <npm>: a v1 agent with its own vault, on a daemon systemd runs with --worker-idle-minutes
export SAMEHOME=1; . t/lib.sh; use "$1" "$2" "$3"; keys; pkill -f t/model.py; sleep 1; export V1=1; model; hosts vault.example.com api.github.com; A=v1$1; ouro stop >/dev/null 2>&1; systemctl --user stop ouro 2>/dev/null; rm -rf "$HOME"/AgentBundles/v1*
export XDG_RUNTIME_DIR="/run/user/$(id -u)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus"
sudo chmod 644 "$CA"/leaf.key; sudo docker rm -f vw >/dev/null 2>&1
sudo docker run -d --name vw -p 8443:80 -v "$CA:/ssl:ro" -e ROCKET_TLS='{certs="/ssl/leaf.pem",key="/ssl/leaf.key"}' -e DOMAIN=https://vault.example.com:8443 -e SIGNUPS_ALLOWED=true -e I_REALLY_WANT_VOLATILE_STORAGE=true vaultwarden/server:latest 2>&1 | tail -1
for i in $(seq 20); do sleep 2; V=$(curl -s --cacert "$CA/ca.pem" -o /dev/null -w "%{http_code}" https://vault.example.com:8443/alive); [ "$V" = 200 ] && break; done; echo "vault answers $V after $i"; [ "$V" = 200 ] || { sudo docker logs vw 2>&1 | tail -15; curl -sv --cacert "$CA/ca.pem" https://vault.example.com:8443/alive 2>&1 | tail -8; }
mkdir -p "$W/fake"; printf '#!/bin/sh\n[ "$1 $2" = "auth token" ] && echo gho_madeupmadeupmadeup\nexit 0\n' > "$W/fake/gh"; chmod +x "$W/fake/gh"; export PATH="$W/fake:$PATH"
bundle "$A" 'for k in ("outward","inner"): d[k]["model"]="claude-made-up"'; echo '{}' > "$B/bundle-meta.json"
printf 'Made-up-Pass-2026!\n' > "$HOME/sec"; chmod 600 "$HOME/sec"
systemctl --user set-environment NODE_EXTRA_CA_CERTS="$NODE_EXTRA_CA_CERTS"
T=200 run ouro vault create --agent "$A" --email a@example.test --server https://vault.example.com:8443 --store plaintext-file --secret-file "$HOME/sec"
T=120 run ouro auth --agent "$A" --provider github-copilot
run ouro service install --init systemd --worker-idle-minutes 10
cat "$HOME/.config/systemd/user/"ouro*.service | grep Exec
systemctl --user reset-failed ouro 2>/dev/null
T=60 run ouro auth verify --agent "$A" --provider github-copilot
T=240 run ouro up --no-repair
journalctl --user -u ouro --no-pager -n 40 -o cat | cut -c1-600
run ouro status
sleep 5; ps -eo pid,ppid,etimes,rss,args | grep -i "[o]uro\|[d]esk" | cut -c1-220
systemctl --user status ouro --no-pager 2>&1 | head -8
echo "--- chat"; T=100 run python3 t/say.py "$A" own "hello there"
echo "--- a message from another agent"; T=150 run ouro msg --to "$A" --why "a test" --from relay "SLOW 15 hello from relay" &
P=$!; for i in 1 2 3 4 5 6 7 8; do sleep 4; echo "t$i $(ps -eo pid,args | grep "[a]gent-entry.js" | cut -c1-160)"; done; wait $P
python3 - ../w/model.jsonl <<'Q'
import json,sys
for l in list(open(sys.argv[1]))[-14:]:
    d=json.loads(l); print(d["role"],repr(d["text"][-200:]),(d["tools"] or [])[:60] if 0 else len(d["tools"] or []),[t for t in d["tools"] or [] if t in("settle","rest","ponder","observe","speak","send_message")])
Q
grep -h "\"level\":\"\(warn\|error\)" "$B"/state/daemon/logs/*.ndjson "$HOME"/.ouro-cli/logs/*.ndjson 2>/dev/null | cut -c1-420 | tail -12; systemctl --user status ouro --no-pager 2>&1 | head -6; which_
