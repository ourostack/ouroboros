# mail2.sh <copy> <v2> <npm>: mail in and out, once the agent lets the sender in (#3658)
COPY=$1; . t/lib.sh; . t/common.sh; pkill -f t/model.py; sleep 1; rm -f ../w/model.jsonl; model; use $1 $2 $3; hosts mail.ouro.bot; patch; bash t/mailsvc.sh; keys; A=mq$1; CH=mail; bundle $A; cred $A; run ouro up --agent $A | tail -1
M=http://127.0.0.1:18090; c() { curl -s -G "$M$1" "${@:2}"; echo; }; ask() { T=120 run ouro msg --to $A --why test "$1" | cut -c1-${2:-900}; }
heard() { python3 - "$1" <<'P'
import json,sys
n=0
for l in open("../w/model.jsonl"):
    d=json.loads(l)
    if d["role"]=="user" and sys.argv[1] in d["text"]: n+=1; print("  model got:", d["text"][-700:].replace("\n"," / "))
print(sys.argv[1], "reached the agent", n, "time(s)")
P
}
PW=made-up-mail-token-1; con "right token" --may-write robin@example.com; ADDR=$(echo $A | tr A-Z a-z)@ouro.bot
run ouro friend create --name Robin --trust family --agent $A | tail -2; F=$(basename $(grep -l Robin $B/friends/*.json | head -1) .json); run ouro friend link $A --friend $F --provider email-address --external-id robin@example.com
echo "--- Robin writes, linked as family but not let in"; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Lunch" --data-urlencode "text=Lunch on Friday?"; sleep 60; heard "Lunch"; ask 'CALL peek_session {"session":"mail:owner-private:mail-screener"}' 1500
echo "--- let in"; ask 'CALL mail_sender {"sender":"robin@example.com","decision":"let_in","reason":"family said so"}'; sleep 45; heard "Lunch on Friday"; c /_sent
echo "--- Robin writes again"; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Dinner" --data-urlencode "text=Dinner on Saturday?"; sleep 45; heard "Dinner on Saturday"; c /_sent
echo "--- writes first, to one it may and one it may not"; ask 'CALL send_message {"sense":"mail","conversation_id":"robin@example.com","text":"Good morning Robin"}'; ask 'CALL send_message {"sense":"mail","conversation_id":"casey@example.org","text":"Good morning Casey"}'; sleep 10; c /_sent
echo "--- the token changes at the service"; c /_token -d t=made-up-mail-token-2; for i in 1 2 3; do sleep 30; run ouro connect mail --agent $A </dev/null | cut -c1-400; done; run ouro doctor --agent $A | grep -i -A1 ' mail'; PW=made-up-mail-token-2; con "new token"; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Tea" --data-urlencode "text=Tea on Sunday?"; sleep 45; heard "Tea on Sunday"
echo "--- the key is gone"; for S in $(security dump-keychain | grep '"acct"' | grep "mail-key/mail_$(echo $A | tr A-Z a-z)" | sed 's/.*="\(.*\)"/\1/'); do security delete-generic-password -a "$S" >/dev/null && echo "deleted $S"; done
run ouro connect mail --agent $A --port 18899 </dev/null; run ouro connect mail --agent $A --rotate-missing-mail-keys </dev/null | tail -4; c /_arrive -d from=robin@example.com -d to=$ADDR --data-urlencode "subject=Cake" --data-urlencode "text=Cake on Monday?"; sleep 45; heard "Cake on Monday"
echo "--- set up while the agent is stopped"; run ouro stop --agent $A | tail -1; run ouro connect mail --agent $A --port 18901 </dev/null; off; which_
