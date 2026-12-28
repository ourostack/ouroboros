# words.sh <copy> <v2> <npm>: which commands ouro's answers tell a person to type (#3652)
. t/lib.sh; model; use $1 $2 $3; keys; A=w$1; bundle $A 'd["plugins"]=["no-such-plugin"]'
q() { run "$@" | cut -c1-900; }
echo "--- never signed in, never started"; for c in status doctor models senses restart stop "backup" "cancel nosuch" "cancel" "auth --provider nosuch"; do q ouro $c --agent $A; done; q ouro msg --to $A --why test hi; q ouro up --agent $A
cred $A >/dev/null; q ouro up --agent $A
echo "--- running"; for c in status doctor models "models --use nope" "models --use nope --lane outward" "models --use github-copilot/nope" senses "senses --pause nosuch" "senses --pause" "senses --resume" "senses nosuch" "cancel nosuch" cancel backup "backup --to /nowhere/x" "auth" "auth --provider openai-codex" "auth --provider minimax" "provider status" "provider refresh" repair "check" "status --json" "doctor --json" "senses --json" restart; do q ouro $c --agent $A </dev/null; done
q ouro connect --help; q ouro msg --help; q ouro msg --to $A "no reason given"; q ouro msg --to nobodyhere --why t hi
q ouro stop --agent $A; q ouro status --agent $A; q ouro doctor --agent $A; q ouro msg --to $A --why t hi; q ouro senses --agent $A; which_
