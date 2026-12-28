# az.sh <copy> <v2> <npm>: phone calls through Azure OpenAI, by adding the flags to the job ouro made (#3704)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; hosts api.twilio.com api.openai.com phone.example.com made-up.openai.azure.com; patch
[ "$SAMEHOME" ] && python3 t/patch.py "$HOME"/.local/bin/ouro-v2 "$HOME"/.local/bin/sense-voice
keys; A=az$1; CH=voice; bundle $A; B=$HOME/AgentBundles/$A.ouro; cred $A; run ouro up --agent $A | tail -1
SID=AC00000000000000000000000000000001; KEY=sk-made-up-key-000000000000000000000000000000000000; echo 18910 > ../w/tunnel; PW="0123456789abcdef0123456789abcdef\n$KEY\n"; con "OpenAI first" --account-sid $SID --public-url https://phone.example.com --port 18910 | tail -5
PL=$HOME/Library/LaunchAgents/bot.ouro.v2.$A.voice.plist; L=bot.ouro.v2.$A.voice; cp $PL base.plist; python3 -c 'import plistlib,sys;print(plistlib.load(open(sys.argv[1],"rb")))' $PL | cut -c1-1500; sense-voice --help 2>&1 | grep -A1 -i 'azure\|transcription-model\|realtime-model\|openai-api'
ONLY=$4
case_() { # case_ <words> <key> <endpoint> <realtime> <transcribe>
  [ "$ONLY" ] && [ "${1#plain}" = "$1" ] && return; echo "--- $1"; (umask 077; echo "$2" > $HOME/az.key; echo 0123456789abcdef0123456789abcdef > $HOME/tw.key); launchctl bootout gui/$(id -u)/$L 2>/dev/null; sleep 2; sudo truncate -s 0 ../w/net.log
  python3 - base.plist $PL "$HOME/az.key" "$3" "$4" "$5" <<'P'
import plistlib,sys
d=plistlib.load(open(sys.argv[1],"rb")); a=d["ProgramArguments"]; key,ep,rt,tr=sys.argv[3:]
def put(f,v):
    if not v: return
    for i,x in enumerate(a):
        if x==f: a[i+1]=v; return
        if x.startswith(f+"="): a[i]=f+"="+v; return
    a.extend([f,v])

if "--keychain" in a: i=a.index("--keychain"); del a[i:i+2]
put("--twilio-auth-token-file",key.replace("az.key","tw.key")); put("--openai-api-key-file",key); put("--azure-endpoint",ep); put("--realtime-model",rt); put("--transcription-model",tr); plistlib.dump(d,open(sys.argv[2],"wb"))
P
  launchctl bootstrap gui/$(id -u) $PL; S=""; for i in 1 2 3 4 5 6 7 8; do sleep 4; S="$S $(launchctl list | awk '/'$L'$/{print $1"/"$2}')"; done; echo "process/last exit every 4 s:$S"; run ouro doctor --agent $A | grep -A2 -i ' voice\|voice:' | head -5; run ouro-v2 senses --bundle $B 2>/dev/null | grep -i voice | cut -c1-500; asks 'openai' 4; }
E=https://made-up.openai.azure.com; G=azure-right-made-up-key
if [ "${1#o}" = "$1" ] || [ "$2" ]; then
case_ "right key and names" $G $E rt-made-up transcribe-made-up; tail -8 ../w/rt.log
case_ "wrong key" azure-wrong-made-up-key $E rt-made-up transcribe-made-up
case_ "missing realtime deployment" $G $E rt-nope transcribe-made-up
case_ "missing transcription deployment" $G $E rt-made-up transcribe-nope
case_ "host does not resolve" $G https://nowhere-made-up-4603.openai.azure.com rt-made-up transcribe-made-up
case_ "plain OpenAI, right key" $KEY "" "" ""
sudo sed -i '' '/api.openai.com/d' /etc/hosts; echo "127.0.0.2 api.openai.com" | sudo tee -a /etc/hosts >/dev/null; case_ "plain OpenAI, host out of reach" $KEY "" "" ""
sudo sed -i '' '/api.openai.com/d' /etc/hosts; echo "127.0.0.1 api.openai.com" | sudo tee -a /etc/hosts >/dev/null; echo "--- it comes back"; for i in 1 2 3 4 5 6 7 8 9 10; do sleep 12; launchctl list | grep "$L$"; ouro doctor --agent $A 2>&1 | grep -A1 -i ' voice' | tr '\n' ' '; echo; done; run ouro doctor --agent $A | grep -A2 -i ' voice\|voice:' | head -5
fi; echo "--- keys in logs"; grep -rlE "azure-right-made-up-key|azure-wrong-made-up-key|sk-made-up-key" $B/state $HOME/Library/Logs $HOME/.ouro-cli 2>/dev/null | head; ls -R $B/state/senses/voice | head -20; tail -n 12 $(find $B/state -path '*voice*' -name '*log*' -type f | head -2) | cut -c1-400
run ouro stop --agent $A | tail -1; off; grep -A12 Traceback ../w/net.out | tail -26; which_
