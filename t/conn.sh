# conn.sh <copy> <v2> <npm>: the ouro connect menu and ouro connect search (#3582)
COPY=$1; . t/lib.sh; . t/common.sh; model; use $1 $2 $3; hosts api.tavily.com api.search.brave.com; patch; keys; A=cn$1; CH=search; bundle $A; B=$HOME/AgentBundles/$A.ouro
ask() { T=120 run ouro msg --to $A --why test "$1" | cut -c1-700; }; menu() { T=60 run ouro connect --agent $A </dev/null | head -${1:-70}; }
echo "--- menu before sign-in"; menu; cred $A; run ouro up --agent $A | tail -1; echo "--- menu, running"; menu
echo "--- search before a key"; ask 'CALL web_search {"query":"made up"}'
if [ "${1#o}" != "$1" ]; then PW="tvly-right-made-up-000000000000\n"; con "a right key"; T=30 run ouro connect search --agent $A </dev/null; which_; exit; fi
sum; echo "--- no key given"; T=30 run ouro connect search --agent $A </dev/null; PW="\n"; con empty; PW="hello\n"; con "not a key"; PW="tvly-wrong-0000000000000000000000\n"; con "wrong Tavily"; PW="BSA-wrong-000000000000000000000\n"; con "wrong Brave"
touch ../w/tavily-down; PW="tvly-right-made-up-000000000000\n"; con "right Tavily, its service busy"; rm ../w/tavily-down; ask 'CALL web_search {"query":"still none"}'
con "right Tavily"; ask 'CALL web_search {"query":"with tavily"}'; menu | grep -i -A3 search; con "Tavily again"; PW="BSA-right-made-up-0000000000000\n"; con "right Brave"; menu | grep -i -A3 search; ask 'CALL web_search {"query":"with both"}'; touch ../w/tavily-down; ask 'CALL web_search {"query":"tavily down, brave left"}'; rm ../w/tavily-down
run ouro restart --agent $A | tail -1; ask 'CALL web_search {"query":"after restart"}'; asks tavily 12; asks brave 12; sum
echo "--- key left lying about?"; grep -rl "right-made-up" $B $HOME/.ouro-cli 2>/dev/null | head; echo "--- a refused sign-in"; echo '{"token":"","base_url":"http://127.0.0.1:9"}' > $HOME/bad.json; run ouro-v2 auth --provider github-copilot --bundle $B --credential-file $HOME/bad.json; menu 14; run ouro stop --agent $A | tail -1; menu 30; which_
