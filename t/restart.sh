# restart.sh <copy> <v2> <npm>
. t/lib.sh; model; use $1 $2 $3; keys; A=r$1; bundle $A; cred $A
run ouro up --agent $A; jobs_; alive $A; run ouro msg --to $A --why test "before restart"
echo "--- restart"; P=$(pidof_ $A); run ouro restart --agent $A; echo "pid $P -> $(pidof_ $A)"; alive $A
run ouro msg --to $A --why test "after restart"
echo "--- restart --json"; P=$(pidof_ $A); run ouro restart --agent $A --json; echo "pid $P -> $(pidof_ $A)"
echo "--- restart during a turn"; (T=80 run ouro msg --to $A --why test "SLOW 25 slow one" > ../w/slow.$1) & sleep 5; P=$(pidof_ $A); run ouro restart --agent $A; echo "pid $P -> $(pidof_ $A)"; wait %1 2>/dev/null || wait; cat ../w/slow.$1; grep -c "slow one" ../w/model.jsonl
echo "--- stopped"; run ouro stop --agent $A; alive $A; run ouro restart --agent $A; alive $A
echo "--- started with other options"; run ouro-v2 up --agent $A --allow-env; run ouro restart --agent $A; alive $A; ps -axo pid,command | grep "[o]uro-v2 up"
run ouro stop --agent $A; ouro-v2 --version
