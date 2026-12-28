# srch.sh <copy> <v2> <npm>: does the agent's own search use the key ouro connect search saved? (#3582)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; hosts api.tavily.com api.search.brave.com; patch; keys; A=sr$1; CH=search; bundle $A; B=$HOME/AgentBundles/$A.ouro; cred $A; run ouro up --agent $A | tail -1
ask() { T=120 run ouro msg --to $A --why test "$1" >../w/o.txt; python3 -c 'import re;s=open("../w/o.txt").read();i=s.find("\"notes\"");print(s[60:160],"...",s[i:i+1500] if i>0 else s[-300:])'; }
PW="tvly-right-made-up-000000000000\n"; con "right Tavily"; ask 'CALL web_search {"query":"with tavily"}'; run ouro restart --agent $A | tail -1; ask 'CALL web_search {"query":"after restart"}'; asks tavily 6; tail -5 ../w/net.out | cut -c1-400
echo "--- menu"; run ouro connect --agent $A </dev/null | grep -A3 "attached\|ready"; run ouro stop --agent $A | tail -1; which_
