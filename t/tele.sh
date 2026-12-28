# tele.sh <copy> <v2> <npm>: ouro connect telegram against a stand-in for Telegram (#3595)
. t/lib.sh; model; use $1 $2 $3; hosts api.telegram.org
[ "$1" = "${1#n}" ] || CA="$CA" python3 t/patch.py "$HOME/.local/bin/ouro-v2" "$HOME"/.local/bin/sense-*
keys; A=t$1; bundle $A; cred $A; run ouro up --agent $A | tail -1
T1=700000001:AAmade-up-token-one-0000000000000000; T2=700000002:AAmade-up-token-two-0000000000000000
say() { curl -s --cacert $CA/ca.pem "https://api.telegram.org/_say" -G --data-urlencode "bot=$1" --data-urlencode "from=$2" --data-urlencode "text=$3" -d name="${4:-Stranger}"; echo; }
sent() { echo "sent on Telegram:"; curl -s --cacert $CA/ca.pem https://api.telegram.org/_sent | python3 -c 'import json,sys; [print("  ",x["bot"],x["how"],x.get("chat_id"),repr(x.get("text",x.get("action","")))[-200:]) for x in json.load(sys.stdin)[-int(sys.argv[1]):]]' ${1:-6}; }
con() { t=$1; shift; echo "--- connect with ${t:0:22}"; printf %s "$t" | T=150 run ouro connect telegram --agent $A --api-key-file /dev/stdin "$@"; }
con nonsense; con 123456789:AAwrong-token-0000000000000000000000; grep -c telegram $B/agent.json; jobs_
con $T1; jobs_; grep -A3 '"telegram"' $B/agent.json
[ "$1" = "${1#n}" ] && { which_; exit; }
echo "--- stranger"; say 700000001 555 "hello from a stranger"; sleep 12; sent; run ouro status --agent $A | tail -8
echo "--- linked friend"; ls $B/friends; echo '{"id":"friend-robin","name":"Robin","trustLevel":"family","role":"friend"}' > /dev/null
run ouro friend create --name Robin --trust family --agent $A; run ouro friend list --agent $A; F=$(ls $B/friends/*.json | xargs grep -l Robin | head -1); F=$(basename "$F" .json); run ouro friend link $A --friend "$F" --provider telegram-user --external-id 777
say 700000001 777 "hello from Robin" Robin; sleep 20; sent 10
echo "--- again, same token"; con $T1 | tail -6
echo "--- after ouro restart"; run ouro restart --agent $A | tail -2; sleep 8; say 700000001 777 "still there?" Robin; sleep 15; sent 6; grep -c getUpdates ../w/net.log
echo "--- another bot"; con $T2; say 700000002 777 "hi second bot" Robin; sleep 15; sent 6; jobs_
echo "--- stop, up"; run ouro stop --agent $A; run ouro up --agent $A | tail -2; sleep 8; say 700000002 777 "back again" Robin; sleep 15; sent 4; run ouro doctor --agent $A | grep -i -A3 telegram; run ouro connect --agent $A </dev/null | head -40
run ouro stop --agent $A; for l in $(launchctl list | awk '/bot.ouro.*'$A'/{print $3}'); do launchctl bootout gui/$(id -u)/$l; done; rm -f $HOME/Library/LaunchAgents/bot.ouro.v2.$A*; which_
