# teams.sh <copy> <v2> <npm>: ouro connect teams against stand-ins for Microsoft (#3650)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; hosts login.microsoftonline.com login.botframework.com smba.trafficmanager.net bot.example.com; patch; keys; A=te$1; CH=teams; bundle $A; cred $A; run ouro up --agent $A | tail -1
APP=11111111-2222-3333-4444-555555555555; TEN=99999999-8888-7777-6666-555555555555
if [ "${1#o}" != "$1" ]; then run ouro connect teams --agent $A </dev/null; PW=right-secret; con flag --app-id $APP --tenant $TEN; mine; which_; exit; fi
sum; echo "--- nothing given"; run ouro connect teams --agent $A </dev/null; PW=right-secret; con "bad id" --app-id nonsense --tenant $TEN; PW=wrong-secret; con "wrong secret" --app-id $APP --tenant $TEN; PW=expired-secret; con "expired secret" --app-id $APP --tenant $TEN; sum; mine
PW=right-secret; con "right secret" --app-id $APP --tenant $TEN; mine; grep -A3 -i '"teams"' $B/agent.json; asks microsoft 4
port() { python3 - $HOME/Library/LaunchAgents/bot.ouro.v2.$A.teams.plist <<'P'
import plistlib,sys,re; a=plistlib.load(open(sys.argv[1],"rb"))["ProgramArguments"]; print(re.search(r"--listen\D+127\.0\.0\.1:(\d+)"," ".join(a)).group(1))
P
}
PT=$(port); echo "listens on $PT"; T_="https://login.botframework.com"
echo "--- a colleague nobody introduced"; web $T_/_deliver -d port=$PT -d user=stranger-1 -d name=Sam --data-urlencode "text=hello from Sam"; sleep 12; web $T_/_chat
echo "--- a linked person"; run ouro friend create --name Robin --trust family --agent $A | tail -2; F=$(basename $(grep -l Robin $B/friends/*.json | head -1) .json); for p in teams-user aad teams-conversation; do run ouro friend link $A --friend $F --provider $p --external-id robin-1; done
web $T_/_deliver -d port=$PT -d user=robin-1 -d name=Robin --data-urlencode "text=hello from Robin"; sleep 15; web $T_/_chat; echo "--- a forged message"; web $T_/_deliver -d port=$PT -d user=robin-1 -d name=Robin -d forged=1 --data-urlencode "text=forged"
echo "--- again; new port; new secret; address"; run ouro connect teams --agent $A </dev/null | tail -8; run ouro connect teams --agent $A --port 18666 </dev/null | tail -8; web $T_/_secret -d s=second-secret; run ouro connect teams --agent $A </dev/null | tail -5; PW=second-secret; con "new secret" | tail -5
rm -f ../w/tunnel; run ouro connect teams --agent $A --public-url https://bot.example.com </dev/null | tail -8; echo 18666 > ../w/tunnel; run ouro connect teams --agent $A --public-url https://bot.example.com </dev/null | tail -8
echo "--- restart"; run ouro restart --agent $A | tail -1; sleep 8; web $T_/_deliver -d port=18666 -d user=robin-1 -d name=Robin --data-urlencode "text=after restart"; sleep 14; web $T_/_chat; run ouro doctor --agent $A | grep -i -A2 teams; run ouro stop --agent $A | tail -1; off; which_
grep -B1 -A12 Traceback ../w/net.out | tail -30
