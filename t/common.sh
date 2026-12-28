con() { w=$1; shift; echo "--- connect: $w"; printf "$PW" | T=${CT:-150} run ouro connect $CH --agent $A --api-key-file /dev/stdin "$@"; }
mine() { launchctl list | grep "v2.$A"; ls $HOME/Library/LaunchAgents 2>/dev/null | grep "v2.$A"; }; sum() { python3 -c 'import hashlib,sys;print("agent.json",hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest()[:12])' $B/agent.json; }
off() { for l in $(launchctl list | awk '/bot.ouro.v2.'$A'/{print $3}'); do launchctl bootout gui/$(id -u)/$l; done; rm -f $HOME/Library/LaunchAgents/bot.ouro.v2.$A*; }
patch() { [ "${COPY#n}" = "$COPY" ] || python3 t/patch.py "$HOME"/.local/bin/ouro-v2 "$HOME"/.local/bin/sense-* | tr '\n' ' '; echo; }
web() { u=$1; shift; curl -s --cacert $CA/ca.pem -G "$u" "$@"; echo; }
asks() { grep "\"host\": \"[^\"]*$1" ../w/net.log | tail -${2:-12} | cut -c1-260; }
