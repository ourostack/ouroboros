# im2.sh <copy> <v2> <npm>: the refusals of ouro connect imessage, with BlueBubbles' stand-in really up (#3634)
. t/lib.sh; . t/common.sh; model; use $1 $2 $3; keys; A=iq$1; CH=imessage; BB=http://127.0.0.1:1234; bundle $A; cred $A; run ouro up --agent $A | tail -1
c() { curl -s -G "$BB$1" "${@:2}"; echo; }; pkill -f t/bb.py; perl -MPOSIX -e 'setsid; exec @ARGV' python3 t/bb.py 1234 >../w/bb.out 2>&1 & 
for i in 1 2 3 4 5 6 7 8 9 10; do curl -s $BB/_hooks >/dev/null && break; sleep 1; done; sum
PW=wrong; con "wrong password"; PW=right-password; c /_set -d private=0; con "Private API off"; c /_set -d private=1 -d signed=0; con "signed out"; c /_set -d signed=1; sum; mine; c /_hooks
pkill -f t/bb.py; con "closed"; sum; run ouro stop --agent $A | tail -1; off; which_
