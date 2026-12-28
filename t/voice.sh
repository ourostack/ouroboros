# voice.sh <copy> <v2> <npm>: ouro connect voice against stand-ins for Twilio, OpenAI and a tunnel (#3680)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; hosts api.twilio.com api.openai.com phone.example.com login.botframework.com; patch; keys; A=vo$1; CH=voice; bundle $A; cred $A; run ouro up --agent $A | tail -1
SID=AC00000000000000000000000000000001; TOK=0123456789abcdef0123456789abcdef; KEY=sk-made-up-key-000000000000000000000000000000000000; URL=https://phone.example.com
if [ "${1#o}" != "$1" ]; then run ouro connect voice --agent $A </dev/null; PW="$TOK\n$KEY\n"; con flag --account-sid $SID --public-url $URL; mine; which_; exit; fi
nums() { web https://api.twilio.com/_numbers; }; rm -f ../w/tunnel
sum; echo "--- nothing given"; run ouro connect voice --agent $A </dev/null; PW="hello\nworld\n"; con "not keys" --account-sid $SID --public-url $URL; PW="ffffffffffffffffffffffffffffffff\n$KEY\n"; con "wrong Twilio token" --account-sid $SID --public-url $URL; PW="$TOK\nsk-wrong-key-00000000000000000000000000000000000000\n"; con "wrong OpenAI key" --account-sid $SID --public-url $URL; sum; mine
PW="$TOK\n$KEY\n"; con "right keys, tunnel down" --account-sid $SID --public-url $URL; mine; nums; asks twilio 8; asks openai 8
PT=$(python3 - $HOME/Library/LaunchAgents/bot.ouro.v2.$A.voice.plist <<'P'
import plistlib,sys,re; a=" ".join(plistlib.load(open(sys.argv[1],"rb"))["ProgramArguments"]); print((re.findall(r"127\.0\.0\.1:(\d+)",a) or ["none"])[0])
P
); echo "listens on $PT"; echo $PT > ../w/tunnel
echo "--- tunnel up"; run ouro connect voice --agent $A </dev/null; nums; P1=$(launchctl list | grep $A); echo "--- once more"; run ouro connect voice --agent $A </dev/null | tail -8; [ "$P1" = "$(launchctl list | grep $A)" ] && echo "same processes"
echo "--- unsigned request"; grep -o 'https://phone[^"]*' ../w/net.log | sort | uniq -c; curl -s -o /dev/null -w '%{http_code}\n' --cacert $CA/ca.pem -d "CallSid=CA1&From=%2B12025550143" "$(web https://api.twilio.com/_numbers | grep -o 'https://phone[^"]*' | head -1)"
echo "--- tunnel leads elsewhere"; echo 1 > ../w/tunnel; run ouro connect voice --agent $A </dev/null | tail -6; T=60 run ouro repair --agent $A </dev/null | grep -i -A3 'voice\|call'; run ouro doctor --agent $A | grep -i -A2 voice; run ouro stop --agent $A | tail -1; off; which_
