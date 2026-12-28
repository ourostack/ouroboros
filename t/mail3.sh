# mail3.sh <copy> <v2> <npm>: mail in and out once a family member lets the sender in (#3658); texts carry the family's words
COPY=$1; . t/lib.sh; . t/common.sh; pkill -f t/model.py; sleep 1; rm -f ../w/model.jsonl; model; use $1 $2 $3; hosts mail.ouro.bot; patch; bash t/mailsvc.sh; keys; A=mr$1; CH=mail; bundle $A; cred $A; run ouro up --agent $A | tail -1
M=http://127.0.0.1:18090; BB=http://127.0.0.1:1234; c() { curl -s -G "$M$1" "${@:2}"; echo; }; b() { curl -s -G "$BB$1" "${@:2}"; echo; }
pkill -f t/bb.py; perl -MPOSIX -e 'setsid; exec @ARGV' python3 t/bb.py 1234 >../w/bb.out 2>&1 & 
for i in 1 2 3 4 5 6 7 8 9 10; do curl -s $BB/_hooks >/dev/null && break; sleep 1; done
heard() { sleep ${2:-45}; python3 - "$1" <<'P'
import json,sys
n=0
for l in open("../w/model.jsonl"):
    d=json.loads(l)
    if d["role"]=="user" and sys.argv[1] in d["text"]: n+=1; print("  model got:", d["text"][-600:].replace("\n"," / "))
print("==", sys.argv[1], "reached the agent", n, "time(s)")
P
}
PW=right-password; CH=imessage; con "texts"; PW=made-up-mail-token-1; CH=mail; con "right token" --may-write robin@example.com; ADDR=$(echo $A | tr A-Z a-z)@ouro.bot
fr() { run ouro friend create --name $1 --trust family --agent $A | grep created; F=$(basename $(grep -l "\"$1\"" $B/friends/*.json | head -1) .json); run ouro friend link $A --friend $F --provider $2 --external-id $3 | head -2; }
fr Parent imessage-handle +12025550123; fr Robin email-address robin@example.com
say() { b /_text -d from=+12025550123 --data-urlencode "text=$1" | cut -c1-200; sleep 25; b /_seen | python3 -c 'import json,sys;print("texts back:",[x["text"][:900] for x in json.load(sys.stdin) if x["text"]][-2:])'; }
echo "--- Robin writes, linked as family but not let in"; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Lunch" --data-urlencode "text=Lunch on Friday?"; heard "Lunch on Friday"; heard "robin@" 1; say 'CALL peek_session {"session":"mail:owner-private:mail-screener"}'
echo "--- let in"; say 'CALL mail_sender {"sender":"robin@example.com","decision":"let_in","reason":"family said so"}'; heard "Lunch on Friday"; c /_sent
echo "--- Robin writes again"; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Dinner" --data-urlencode "text=Dinner on Saturday?"; heard "Dinner on Saturday"; c /_sent
echo "--- the key is gone, then a new one"; for S in $(security dump-keychain | grep '"acct"' | grep "mail-key/mail_$(echo $A | tr A-Z a-z)" | sed 's/.*="\(.*\)"/\1/'); do security delete-generic-password -a "$S" >/dev/null 2>&1 && echo "deleted $S"; done
run ouro connect mail --agent $A --rotate-missing-mail-keys </dev/null | tail -2; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Cake" --data-urlencode "text=Cake on Monday?"; heard "Cake on Monday" 60; c /_sent
echo "--- texts: BlueBubbles closed, doctor a while later"; pkill -f t/bb.py; for i in 1 2 3; do sleep 40; run ouro doctor --agent $A | grep -A1 -i ' imessage'; done; run ouro stop --agent $A | tail -1; off; which_
