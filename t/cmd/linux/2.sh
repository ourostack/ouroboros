. t/lib.sh; model; use new $NEWV $NEWN; bundle ada
run ouro-v2 help auth; run ouro-v2 help up; run ouro-v2 auth status --bundle $B
run ouro-v2 up --bundle $B --credential-file $HOME/cred.json
daemons; run ouro status --agent ada; run ouro-v2 run-turn --help; run ouro msg --to ada --why test "hello there"
run ouro restart --agent ada; daemons; cat $B/state/*.log | tail -20; tail -c 600 ../w/model.jsonl
