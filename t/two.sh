# two.sh <copy> <v2> <npm>: one agent on two made-up Macs, the person's (Messages) and the agent's (BlueBubbles) (#3752, #3580)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; keys; A=tw$1; BB=http://127.0.0.1:1234; bundle $A 'd["sync"]={"enabled":True}; d["senses"]["imessage"]={"enabled":True,"listen":"127.0.0.1:18799"}'; B=$HOME/AgentBundles/$A.ouro
W2=$PWD/../w/$1/mac2; REM=$PWD/../w/$1/remote.git; mkdir -p $W2/AgentBundles $W2/.ouro-cli; W2=$(cd $W2; pwd); git init -q --bare -b main $REM; REM=$(cd $REM; pwd); B2=$W2/AgentBundles/$A.ouro
git config --global user.name "Made Up"; git config --global user.email made-up@example.test; mkdir -p $B/state; (umask 077; openssl rand -base64 32 > $B/state/copies.key)
python3 t/chatdb.py | tail -1; python3 t/sent.py x "" >/dev/null; cred $A
id_() { python3 -c 'import uuid;print(str(uuid.uuid4()))'; }; P=$(id_); O=$(id_)
for f in "$P Pat imessage-handle +12025550123" "$O Owner local $(id -un)"; do set -- $f; python3 - $B "$@" <<'Q'
import json,sys
b,i,n,p,e=sys.argv[1:]; t="2026-12-28T00:00:00.000Z"
json.dump({"id":i,"name":n,"role":"friend","trustLevel":"family","connections":[],"externalIds":[{"provider":p,"externalId":e,"linkedAt":t}],"tenantMemberships":[],"toolPreferences":{},"notes":{},"totalTokens":0,"createdAt":t,"updatedAt":t,"schemaVersion":1,"kind":"human"},open(f"{b}/friends/{i}.json","w"),indent=1)
Q
done
git -C $B init -q -b main; git -C $B add -A; git -C $B commit -qm "made up"; git -C $B remote add origin $REM; git -C $B push -q -u origin main; git clone -q $REM $B2; mkdir -p $B2/state; cp -p $B/state/copies.key $B2/state/
echo '{"schemaVersion":1,"machineId":"machine_agentmac","hostnameAliases":["agentmac.local"],"createdAt":"2026-12-28T00:00:00.000Z","updatedAt":"2026-12-28T00:00:00.000Z"}' > $W2/.ouro-cli/machine.json
two() { (export HOME=$W2; unset SAMEHOME; "$@"); }; bg() { perl -MPOSIX -e 'setsid; exec @ARGV' "$@"; }
run ouro up --agent $A | tail -1; run ouro connect-messages | head -3
echo "--- the agent's Mac"; mkdir -p $W2/.local; ln -s $HOME/.local/bin $W2/.local/bin; cp $HOME/cred.json $W2/cred.json; two keys; two cred $A
two bg ouro-v2 up --foreground --bundle $B2 > ../w/$COPY/up2.log 2>&1 & 
sleep 12; pkill -f t/bb.py; sleep 1; bg python3 t/bb.py 1234 >../w/bb.out 2>&1 & 
for i in $(seq 60); do curl -s -m 3 $BB/_hooks && break; sleep 2; done; echo " bluebubbles answered after $i tries"; (umask 077; echo right-password > $W2/pw; echo made-up-hook-secret-0123456789abcdef > $W2/hook); mkdir -p $B2/state/senses/imessage-staging
two bg sense-imessage --sense-socket $B2/state/sense.sock --token-file $B2/state/sense-tokens/imessage.token --listen 127.0.0.1:18799 --server-url $BB --allow-loopback-http --password-file $W2/pw --webhook-secret-file $W2/hook --staging-dir $B2/state/senses/imessage-staging > ../w/$COPY/im2.log 2>&1 & 
sleep 3; for i in 1 2 3 4 5; do curl -s -m 20 -X POST "$BB/api/v1/webhook?password=right-password" -H 'Content-Type: application/json' -d '{"url":"http://127.0.0.1:18799/webhook?secret=made-up-hook-secret-0123456789abcdef","events":["new-message"]}' && break; sleep 3; done; curl -s $BB/_hooks | cut -c1-90; echo
look() { echo "- person's Mac"; T=60 run ouro doctor --agent $A | grep -i ' copies\| imessage\|late\|read_chat\|timed'| cut -c1-700; echo "- agent's Mac"; two run ouro-v2 doctor --bundle $B2 | grep -i ' copies\| imessage\|late\|read_chat\|timed'| cut -c1-900; ps -axo pid,etime,command | grep '[i]msg' | cut -c1-200; git -C $REM for-each-ref --format='%(refname)' | sed 's/[0-9a-f]\{16,\}/…/g' | sort | uniq -c; }
sleep 60; look; [ "$ONLYFILES" ] || {
sleep 60; echo "--- two texts leave the person's Mac"; T1=$(python3 t/sent.py MADEUP-L1-$A "made late one"); T2=$(python3 t/sent.py MADEUP-L2-$A "made late two"); T3=$(python3 t/sent.py MADEUP-L3-$A "in time"); echo "sent $T1 $T2 $T3"
say2() { curl -s -G $BB/_text -d from=+12025550123 -d guid=$1 -d sent=$2 --data-urlencode "text=$3"; echo; }; say2 MADEUP-L3-$A $T3 "in time"; sleep 80; say2 MADEUP-L1-$A $T1 "made late one"; sleep 20; say2 MADEUP-L2-$A $T2 "made late two"
for i in 1 2 3; do sleep 40; echo "--- $((i*40)) s after"; look; done; two run ouro-v2 status --bundle $B2 | grep -i 'late\|timed\|came in' | cut -c1-900
curl -s $BB/_seen | python3 -c 'import json,sys;print("texts back:",[x["text"][-60:] for x in json.load(sys.stdin) if x["text"]])'; }
two pin; mkdir -p $W2/.ouro-cli/bin; cp -Rn $HOME/.ouro-cli/bin/ $W2/.ouro-cli/bin/; two ouro --version 2>&1 | tail -2; echo "--- files of one chat, asked on the agent's Mac"; two python3 t/say.py $A $O 'CALL read_chat {"chat":"+12025550141"}' 'CALL read_chat {"chat":"+12025550141","files":"voice_notes"}' 'CALL read_chat {"chat":"+12025550141","files":"all"}' | cut -c1-2600
find $W2 -type f \( -name '*.m4a' -o -name '*.png' \) -exec shasum {} \; | sed "s#$W2#MAC2#" | cut -c1-220; echo originals; shasum ~/Library/Messages/Attachments/0[235]/*/*/* | cut -c1-140; git -C $REM for-each-ref --format='%(refname)' | sed 's/[0-9a-f]\{16,\}/…/g' | sort | uniq -c
echo "--- logs"; tail -5 ../w/$COPY/up2.log | cut -c1-300; tail -4 ../w/$COPY/im2.log | cut -c1-300
pkill -f "sense-imessage --sense-socket $B2"; pkill -f "up --foreground --bundle $B2"; pkill -f t/bb.py; run ouro stop --agent $A | tail -1; off; which_
