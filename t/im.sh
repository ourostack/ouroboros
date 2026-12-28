# im.sh <copy> <v2> <npm>: ouro connect imessage against a made-up BlueBubbles (#3634)
. t/lib.sh; model; use $1 $2 $3; keys; A=im$1; BB=http://127.0.0.1:1234; bundle $A; cred $A; run ouro up --agent $A | tail -1
bb() { perl -MPOSIX -e 'setsid; exec @ARGV' python3 t/bb.py 1234 >../w/bb.out 2>&1 & sleep 2; }; c() { curl -s -G "$BB$1" "${@:2}"; echo; }
con() { w=$1; shift; echo "--- connect: $w"; printf %s "$PW" | T=150 run ouro connect ${CH:-imessage} --agent $A --api-key-file /dev/stdin "$@"; }
mine() { launchctl list | grep "v2.$A"; ls $HOME/Library/LaunchAgents 2>/dev/null | grep "v2.$A"; }; sum() { python3 -c 'import hashlib,sys;print("agent.json",hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest()[:12])' $B/agent.json; }
if [ "${1#o}" != "$1" ]; then bb; for x in imessage bluebubbles; do run ouro connect $x --agent $A </dev/null; echo right-password | run ouro connect $x --agent $A; done; mine; c /_hooks; which_; pkill -f t/bb.py; exit; fi
sum; echo "--- nothing given"; run ouro connect imessage --agent $A </dev/null
PW=right-password; con "BlueBubbles closed"; bb; PW=wrong; con "wrong password"; PW=right-password; c /_set -d private=0; con "Private API off"; c /_set -d private=1 -d signed=0; con "signed out"; c /_set -d signed=1; sum; mine
con "right password"; mine; c /_hooks | sed 's/secret=[^"]*/secret=.../'; grep -A3 -i 'imessage\|bluebubbles' $B/agent.json
echo "--- stranger"; c /_text -d from=%2B12025550199 --data-urlencode "text=hello from a stranger"; sleep 12; c /_seen | tr '}' '\n' | grep message/text; run ouro status --agent $A | tail -3
echo "--- friend"; run ouro friend create --name Robin --trust family --agent $A | tail -2; F=$(basename $(grep -l Robin $B/friends/*.json | head -1) .json); run ouro friend link $A --friend $F --provider imessage-handle --external-id +12025550143
c /_text -d from=%2B12025550143 -d guid=robin-1 --data-urlencode "text=hello from Robin"; sleep 15; c /_text -d from=%2B12025550143 -d guid=robin-1 --data-urlencode "text=hello from Robin"; sleep 8; echo "sent to people:"; c /_seen | tr '}' '\n' | grep message/text
echo "--- changed password"; c /_set -d password=new-password; con "old password again" | tail -5; PW=new-password; con "new password"; c /_hooks | tr '}' '\n' | grep -c '"id"'
con "another port" --port 18777 | tail -5; c /_hooks | tr '}' '\n' | grep -o 'http[^?]*'; c /_text -d from=%2B12025550143 --data-urlencode "text=after moving"; sleep 14; c /_seen | tr '}' '\n' | grep message/text | tail -2
echo "--- restart"; run ouro restart --agent $A | tail -1; sleep 10; c /_text -d from=%2B12025550143 --data-urlencode "text=after restart"; sleep 14; c /_seen | tr '}' '\n' | grep message/text | tail -2
echo "--- a second agent on the same BlueBubbles"; A1=$A; A=${A}b; bundle $A; cred $A; run ouro up --agent $A | tail -1; con second; mine; A=$A1; B=$HOME/AgentBundles/$A.ouro
pkill -f t/bb.py; echo "--- run again, BlueBubbles closed"; run ouro connect imessage --agent $A </dev/null; run ouro doctor --agent $A | grep -i -A2 imessage; for x in $A ${A}b; do run ouro stop --agent $x | tail -1; done; which_
