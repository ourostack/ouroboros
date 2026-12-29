# im4758.sh <released|fix>: what doctor says about iMessage while BlueBubbles is up, closed and up again
. t/lib.sh; model; use n$1 $NEWV $NEWN; keys
if [ "$1" = fix ]; then
  for p in ouro-v2 sense-imessage; do cp -f "$R/src/engine/target/debug/$p" "$HOME/.local/bin/$p"; done
  "$HOME/.local/bin/ouro-v2" --version; shasum -a 256 "$HOME/.local/bin/sense-imessage"
fi
A=im4758; bundle $A; cred $A; run ouro up --agent $A | tail -1
bb() { perl -MPOSIX -e 'setsid; exec @ARGV' python3 t/bb.py 1234 >../w/bb.out 2>&1 &
  for i in $(seq 1 40); do curl -s -m 2 http://127.0.0.1:1234/_hooks >/dev/null && { echo "stand-in up"; curl -s -m 5 -X POST -H 'Content-Type: application/json' -d '{"limit":1}' 'http://127.0.0.1:1234/api/v1/message/query?password=right-password'; echo; return; }; sleep 1; done
  echo "stand-in never came up"; cat ../w/bb.out; exit 1; }
doc() { echo "=== $1"; run ouro doctor --agent $A > ../w/doc.txt; grep -i 'imessage\|bluebubbles\|^\[exit' ../w/doc.txt; }
bb; printf right-password | T=150 run ouro connect imessage --agent $A --api-key-file /dev/stdin || exit 1
sleep 45; doc "BlueBubbles up"
pkill -f t/bb.py; sleep 45; doc "BlueBubbles closed"
sleep 30; doc "BlueBubbles closed, 30 s later"
bb; sleep 45; doc "BlueBubbles up again"
echo "=== log"; find $HOME/AgentBundles/$A.ouro/state $HOME/Library/Logs -name '*imessage*' -type f 2>/dev/null | while read -r f; do echo "$f"; grep -c catch_up_failed "$f"; done
run ouro stop --agent $A | tail -1; which_
