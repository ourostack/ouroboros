. t/lib.sh; . t/common.sh; model; use nM v2-2.0.33 3340; csrutil status; sw_vers; ls -la $HOME/Library/Messages; open -a Messages; sleep 15; ls -laR $HOME/Library/Messages | head -20; sqlite3 $HOME/Library/Messages/chat.db .schema | grep -i "create table" | cut -c1-3000; pkill -x Messages
echo "--- connect-messages"; keys; bundle mxM; cred mxM; run ouro up --agent mxM | tail -1; run ouro connect-messages --agent mxM </dev/null; run ouro connect-messages --help | head -30; run ouro doctor --agent mxM | grep -i -A1 'read_chat\|messages\|macos'
which imsg; find $HOME/.ouro-cli -iname '*imsg*' | head; launchctl list | grep -i ouro; cat $HOME/Library/LaunchAgents/*imsg*  $HOME/Library/LaunchAgents/*messages* 2>/dev/null | head -60
ask() { T=120 run ouro msg --to mxM --why test "$1" | cut -c1-1500; }; ask hello; python3 - <<'P'
import json
for t in json.load(open("../w/model.jsonl.tools")):
    f=t.get("function",t)
    if f.get("name")=="read_chat": print(json.dumps(f,indent=1))
P
ask 'CALL read_chat {}'
sudo sqlite3 "/Library/Application Support/com.apple.TCC/TCC.db" "select service,client,auth_value from access where service like '%AllFiles%'"; run ouro stop --agent mxM | tail -1
